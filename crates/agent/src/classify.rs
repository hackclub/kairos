use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use kairos_core::event::{App, Class, Testing};
use kairos_core::exclude::Exclusions;
use kairos_core::project::{own_folder, project_from_files, project_of, tool_folder, Project};
use kairos_core::sources::wsl::{distro_root, windows_path};
use kairos_core::sources::t3code::Titled;
use kairos_core::sources::{antigravity, opencode, t3code};

use crate::remote::{self, Answer};
use crate::vscode;
use crate::wsl::{self, Distros};

const TERMINALS: &[&str] = &[
    "kitty", "alacritty", "foot", "footclient", "wezterm", "wezterm-gui", "gnome-terminal",
    "gnome-terminal-server", "konsole", "xterm", "urxvt", "st", "tilix", "terminator", "ghostty",
    "xfce4-terminal", "lxterminal", "sakura", "rio", "contour", "com.mitchellh.ghostty",
    "org.wezfurlong.wezterm", "windowsterminal", "openconsole", "conhost", "mintty", "tabby", "hyper",
    "warp", "iterm2", "com.apple.terminal", "com.googlecode.iterm2", "dev.warp.warp", "net.kovidgoyal.kitty",
    "org.alacritty", "com.github.wez.wezterm", "co.zeit.hyper", "ptyxis", "org.gnome.ptyxis", "kgx",
    "org.gnome.console", "cosmic-term", "com.system76.cosmicterm", "mate-terminal", "qterminal", "guake", "yakuake",
    "conemu", "conemu64",
];
// Between ConEmu and each tab's shell, in the folder the tab started in.
const CONEMU_SERVERS: &[&str] = &["conemuc", "conemuc64"];
const CONSOLE_HOSTS: &[&str] = &["conhost", "openconsole"];
pub const CONSOLE_WINDOW: &str = "ConsoleWindowClass";
const SHELLS: &[&str] = &[
    "bash", "zsh", "fish", "sh", "dash", "nu", "xonsh", "tcsh", "ksh", "elvish", "pwsh", "powershell", "cmd",
    "wsl",
];
const BROWSERS: &[&str] = &[
    "firefox", "chromium", "chrome", "google-chrome", "brave", "zen", "librewolf", "vivaldi",
    "msedge", "microsoft-edge", "opera", "arc", "safari",
];
const AGENT_APPS: &[&str] = &[
    "antigravity", "com.anthropic.claude", "claude-desktop", "com.t3tools.t3code", "t3code", "chatgpt",
    "com.anthropic.claudefordesktop", "com.openai.chat", "hermes", "codex", "com.openai.codex", "t3-code",
    // OpenCode's desktop app: `ai.opencode` on Linux (window class `ai.opencode.desktop`, the Mac bundle id too),
    // OpenCode.exe on Windows. Its CLI never owns a window, the terminal does.
    "opencode", "ai.opencode",
    "com.google.antigravity",
];
// Languages and engines that run a project's code from its folder, so a testing window they show is the project running.
const RUNTIMES: &[&str] = &[
    "node", "nodejs", "deno", "bun", "python", "python3", "pythonw", "py", "pypy", "pypy3", "java", "javaw", "dotnet",
    "ruby", "php", "perl", "lua", "luajit", "love", "dart", "julia", "rscript", "electron",
];
const AGENT_CLIS: &[&str] = &["claude", "codex", "opencode", "agy", "gemini", "qwen", "kilo", "copilot", "pi", "hermes", "amp", "freebuff", "fx"];
const EDITORS: &[&str] = &[
    "code", "code-oss", "vscode", "codium", "vscodium", "cursor", "windsurf", "zed", "zeditor",
    "zed-editor", "dev.zed.zed", "nvim", "neovide", "vim", "gvim", "nano", "helix", "hx", "emacs",
    "kak", "micro", "lapce", "kate", "gedit", "sublime_text", "idea", "pycharm", "webstorm", "clion",
    "goland", "rustrover", "phpstorm", "rubymine", "rider", "datagrip", "godot", "godot4", "org.godotengine.godot", "idea64", "pycharm64",
    "webstorm64", "rustrover64", "clion64", "goland64", "phpstorm64", "rubymine64", "rider64", "datagrip64",
    "notepad++", "devenv", "xcode", "com.apple.dt.xcode", "com.microsoft.vscode", "com.microsoft.vscodeinsiders",
    "com.vscodium", "com.exafunction.windsurf", "com.google.android.studio", "studio64",
    // An editor with Google's agent in a side panel, like VS Code with an agent extension. On a Mac its program is
    // `Electron`, so only its bundle id names it. The Antigravity app (`antigravity`) stays an agent app.
    "antigravity-ide", "com.google.antigravity-ide",
    "trae", "com.trae.app", "eclipse",
];

/// Lowercase, without `.exe`, spaces as dashes the way the name lists write them (`T3 Code (Beta).exe`).
pub fn normalize(name: &str) -> String {
    let lower = name.to_lowercase().replace(' ', "-");
    match lower.strip_suffix(".exe") {
        Some(stem) => stem.to_string(),
        None => lower,
    }
}

pub(crate) fn is_one_of(set: &[&str], name: &str) -> bool {
    !name.is_empty()
        && set.iter().any(|b| {
            name == *b
                || name
                    .strip_prefix(b)
                    .is_some_and(|rest| rest.starts_with(['-', '.', '_']))
        })
}

pub fn is_console_host(name: &str) -> bool {
    is_one_of(CONSOLE_HOSTS, name)
}

pub fn is_terminal(name: &str, wclass: &str) -> bool {
    is_one_of(TERMINALS, name) || is_one_of(TERMINALS, &wclass.to_lowercase())
}

pub fn is_browser(name: &str, wclass: &str) -> bool {
    is_one_of(BROWSERS, name) || is_one_of(BROWSERS, wclass)
}

const T3_CODE: &[&str] = &["com.t3tools.t3code", "t3code", "t3-code"];
const T3_PROJECTS_FOR: Duration = Duration::from_secs(20);
const T3_THREADS_FOR: Duration = Duration::from_secs(3);

// T3 Code shows every project in one window and starts no process in a project until a thread runs. Its title names the
// open thread's project and its own store says which folder that is.
struct T3List {
    at: Instant,
    /// The window title it was read for.
    title: String,
    projects: Vec<t3code::Listed>,
}

impl T3List {
    fn holds(&self, title: &str) -> bool {
        let age = self.at.elapsed();
        match t3code::titled(title, &self.projects) {
            Titled::Folder(_) => age < T3_PROJECTS_FOR,
            // The project or the thread may be newer than the list, or renamed since.
            _ if self.title != title => false,
            Titled::Elsewhere(_) => age < T3_THREADS_FOR,
            Titled::Unknown => age < T3_PROJECTS_FOR,
        }
    }
}

fn t3_projects(title: &str) -> Vec<t3code::Listed> {
    static READ: Mutex<Option<T3List>> = Mutex::new(None);
    let mut read = READ.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(list) = read.as_ref().filter(|l| l.holds(title)) {
        return list.projects.clone();
    }
    // While T3 Code has its store locked, the last list read still holds.
    let projects = t3code::try_projects(&t3code::default_dbs()).or_else(|| read.take().map(|l| l.projects)).unwrap_or_default();
    *read = Some(T3List { at: Instant::now(), title: title.to_string(), projects: projects.clone() });
    projects
}

const OPENCODE_DESKTOP: &[&str] = &["opencode", "ai.opencode"];
const OPENCODE_TUI_FOR: Duration = Duration::from_secs(5);

#[derive(Debug, PartialEq)]
enum OpenCode {
    Tui,
    /// The server a TUI starts for itself.
    Service,
    /// Run by something else (`serve`, `web`, `acp`, `run`), whose prompts land in the same database.
    Other,
}

/// What an OpenCode process is. npm's `opencode` is a node script that starts the real binary, so one TUI can be two.
fn opencode<P: Procs>(p: &P, pid: u32) -> Option<OpenCode> {
    let (name, comm) = (p.name(pid), p.comm(pid));
    let node = matches!(name.as_str(), "node" | "bun");
    if !node && name != "opencode" && comm != "opencode" {
        return None;
    }
    let args = p.cmdline(pid);
    if node && !args.iter().take(3).any(|a| a.replace('\\', "/").contains("/opencode-ai/")) {
        return None;
    }
    let flags = || args.iter().skip(1).take(3);
    if flags().any(|a| a == "--service") {
        Some(OpenCode::Service)
    } else if flags().any(|a| matches!(a.as_str(), "serve" | "web" | "acp" | "run")) {
        Some(OpenCode::Other)
    } else {
        Some(OpenCode::Tui)
    }
}

/// Where an OpenCode TUI's session is when its own folder is no project (it was started in home and `/cd` moved the
/// session). Only with one TUI running and nothing else writing prompts, since which session a TUI shows can't be told.
/// `folder` gets the TUI's first process.
fn moved_tui_folder<P: Procs>(p: &P, agent: u32, folder: impl FnOnce(u32) -> Option<PathBuf>) -> Option<PathBuf> {
    if opencode(p, agent) != Some(OpenCode::Tui) {
        return None;
    }
    let tree = p.tree();
    let mut tuis = Vec::new();
    for pid in tree.pids() {
        match opencode(p, pid) {
            Some(OpenCode::Other) => return None,
            Some(OpenCode::Tui) if tree.parent(pid).and_then(|up| opencode(p, up)) != Some(OpenCode::Tui) => tuis.push(pid),
            _ => {}
        }
    }
    match tuis[..] {
        [tui] => folder(tui),
        _ => None,
    }
}

fn opencode_tui_folder(tui: u32) -> Option<PathBuf> {
    // A prompt from before kairosd first saw this TUI may be another one's, long closed.
    static SEEN: Mutex<Option<(u32, i64)>> = Mutex::new(None);
    static READ: Mutex<Option<(Instant, i64, Option<PathBuf>)>> = Mutex::new(None);
    let since = {
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        match *seen {
            Some((pid, at)) if pid == tui => at,
            _ => {
                let now = chrono::Utc::now().timestamp_millis();
                *seen = Some((tui, now));
                now
            }
        }
    };
    let mut read = READ.lock().unwrap_or_else(|e| e.into_inner());
    match &*read {
        Some((at, from, folder)) if *from == since && at.elapsed() < OPENCODE_TUI_FOR => folder.clone(),
        _ => {
            let folder = opencode::tui_folder(&opencode::default_db(), since);
            *read = Some((Instant::now(), since, folder.clone()));
            folder
        }
    }
}

pub fn is_opencode_desktop(name: &str, wclass: &str) -> bool {
    is_one_of(OPENCODE_DESKTOP, name) || is_one_of(OPENCODE_DESKTOP, &wclass.to_lowercase())
}

const CLAUDE_DESKTOP: &[&str] = &["claude-desktop", "com.anthropic.claude", "com.anthropic.claudefordesktop"];
// On Windows the app is ChatGPT.exe in the package OpenAI.Codex.
const CODEX_APP: &[&str] = &["codex", "com.openai.codex", "openai.codex"];
const ANTIGRAVITY_APP: &[&str] = &["antigravity", "antigravity-app", "com.google.antigravity"];

/// Which agent app an `agent_app` window belongs to, for the ones whose logs say a prompt was typed in them.
pub fn agent_app(name: &str, wclass: &str) -> Option<App> {
    let wclass = wclass.to_lowercase();
    if is_one_of(CLAUDE_DESKTOP, name) || is_one_of(CLAUDE_DESKTOP, &wclass) || name == "claude" || wclass == "claude" {
        Some(App::ClaudeDesktop)
    } else if is_one_of(CODEX_APP, name) || is_one_of(CODEX_APP, &wclass) {
        Some(App::CodexApp)
    } else if is_opencode_desktop(name, &wclass) {
        Some(App::OpencodeDesktop)
    } else if !is_editor_app(name, &wclass) && (ANTIGRAVITY_APP.contains(&name) || ANTIGRAVITY_APP.contains(&wclass.as_str())) {
        Some(App::AntigravityApp)
    } else if is_one_of(T3_CODE, name) || is_one_of(T3_CODE, &wclass) {
        Some(App::T3Code)
    } else if is_amp_app(name, &wclass) {
        Some(App::AmpApp)
    } else {
        None
    }
}

// Amp.exe on Windows. The CLI is `amp` too, and never has a window of its own.
fn is_amp_app(name: &str, wclass: &str) -> bool {
    name == "amp" || [name, wclass].iter().any(|n| is_one_of(&["amp-desktop", "com.ampcode.amp"], n))
}

fn is_agent_app(name: &str, wclass: &str) -> bool {
    !is_editor_app(name, wclass) && (is_one_of(AGENT_APPS, name) || is_one_of(AGENT_APPS, wclass) || wclass == "claude" || is_amp_app(name, wclass))
}

fn console_title(title: &str) -> &str {
    let mut s = title.trim();
    for prefix in ["Select ", "Administrator:"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim_start();
        }
    }
    s
}

pub fn is_agent_title(title: &str) -> bool {
    let title = console_title(title);
    let lower = title.to_lowercase();
    // Pi titles its terminal "π - <folder>"; "pi", "amp" and "fx" are inside too many words to look for.
    title.starts_with(|c: char| c == '✳' || ('\u{2800}'..='\u{28ff}').contains(&c))
        || title.starts_with("π - ")
        || AGENT_CLIS.iter().filter(|n| !matches!(**n, "pi" | "amp" | "fx")).any(|n| lower.contains(n))
}

const GODOT: &[&str] = &["godot", "godot4", "org.godotengine.godot"];

/// An editor by its executable or window class alone (a JetBrains IDE started through java needs its command line too).
pub fn is_editor_app(name: &str, wclass: &str) -> bool {
    is_one_of(EDITORS, name) || is_one_of(EDITORS, wclass) || wclass.starts_with("jetbrains-")
}

/// Only a whole match, and the list's own spelling, so nothing else of a program's name or a window's class is sent.
fn listed_editor(name: &str, wclass: &str) -> Option<&'static str> {
    let wclass = wclass.to_lowercase();
    let listed = |n: &str| EDITORS.iter().copied().find(|e| *e == n);
    listed(name).or_else(|| listed(&wclass))
}

fn is_godot(name: &str, wclass: &str) -> bool {
    is_one_of(GODOT, name) || is_one_of(GODOT, &wclass.to_lowercase())
}

/// Whether a window's title can change how it's classified: a browser tab titled as an agent session, or the folder an
/// editor or agent app window shows (one process can show several, a window each).
pub fn titles_matter(name: &str, wclass: &str) -> bool {
    is_browser(name, wclass) || is_editor_app(name, wclass) || is_agent_app(name, wclass)
}

fn is_editor<P: Procs>(p: &P, name: &str, wclass: &str, pid: u32) -> bool {
    is_editor_app(name, wclass)
        || (name == "java"
            && p.cmdline(pid).iter().any(|a| {
                let a = a.to_lowercase();
                a.contains("jetbrains") || a.contains("intellij")
            }))
}

/// Whether a window is a terminal's.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Terminal {
    Yes,
    /// An app off the list whose shell didn't take the last keystroke: its other windows may be what's used.
    Untyped,
    No,
    /// A browser, an editor or an agent app: no shell makes it one.
    Never,
}

impl Terminal {
    /// Its window can turn into a terminal's, or stop being one, while it stays in front.
    pub fn has_shell(self) -> bool {
        matches!(self, Terminal::Yes | Terminal::Untyped)
    }
}

/// An app off the list is a terminal when it runs a shell on a terminal device that isn't its own (one it was started
/// from): a terminal nobody listed, or one built into another app. Terminal's `login` sits between it and its shell.
#[cfg(unix)]
fn runs_a_shell<P: Procs>(p: &P, pid: u32) -> Terminal {
    let own = p.tty(pid);
    let shells = p.tree().descendants(pid).into_iter().take_while(|&(_, d)| d <= 2).filter_map(|(c, d)| {
        let shell = is_one_of(SHELLS, &p.name(c)) || is_one_of(SHELLS, &p.comm(c));
        let placed = d == 1 || p.tree().parent(c).is_some_and(|up| p.name(up) == "login");
        p.tty(c).filter(|&t| shell && placed && Some(t) != own)
    });
    shells.fold(Terminal::No, |is, tty| if is == Terminal::Yes || p.typed_into(tty) { Terminal::Yes } else { Terminal::Untyped })
}

/// Windows doesn't report terminal devices: only listed terminals and console windows count there.
#[cfg(windows)]
fn runs_a_shell<P: Procs>(_p: &P, _pid: u32) -> Terminal {
    Terminal::No
}

/// Which window has the keyboard, given the topmost normal window and the big panels floating above it (macOS).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Default)]
pub struct PanelFocus {
    under: Option<u32>,
    since: f64,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
impl PanelFocus {
    /// A terminal's panel (`keys`: the app's terminal took the last keystroke, at `key_at`) when the normal window in
    /// front isn't the same app's. When it is, the keys may have gone to that window instead (typing in an app makes it
    /// the active one, its window on top). Keys from before the app underneath came to the front don't count either: they
    /// may have gone to the panel's app while its own window was there.
    pub fn front(&mut self, normal: Option<(u32, u64)>, panels: &[(u32, u64)], now: f64, key_at: Option<f64>, keys: impl Fn(u32) -> bool) -> Option<(u32, u64)> {
        let app = normal.map(|(pid, _)| pid);
        if app != self.under {
            (self.under, self.since) = (app, now);
        }
        if key_at.is_none_or(|at| at <= self.since) {
            return normal;
        }
        panels.iter().copied().find(|&(pid, _)| Some(pid) != app && keys(pid)).or(normal)
    }
}

/// Whether the window is a terminal's: a console window, a listed terminal, or another app that runs a shell. Browsers,
/// editors (whose built-in terminals are their own) and agent apps run shells too and stay what they are.
/// Asked before the tree is cut down to the window's sessions: a tmux pane doesn't show the client the keys go through.
pub fn terminal_window<P: Procs>(p: &P, pid: u32, wclass: &str) -> Terminal {
    let (name, lower) = (p.name(pid), wclass.to_lowercase());
    if wclass == CONSOLE_WINDOW || is_terminal(&name, &lower) {
        Terminal::Yes
    } else if is_browser(&name, &lower) || is_agent_app(&name, &lower) || name == "claude" || is_editor(p, &name, &lower, pid) {
        Terminal::Never
    } else {
        runs_a_shell(p, pid)
    }
}

/// Terminals and editors are classed by the processes they run, which can change while the window stays in front.
pub fn runs_children(name: &str, wclass: &str) -> bool {
    let lower = wclass.to_lowercase();
    wclass == CONSOLE_WINDOW
        || [name, lower.as_str()].iter().any(|n| is_one_of(TERMINALS, n) || is_one_of(EDITORS, n))
        || lower.starts_with("jetbrains-")
}

#[derive(Default, Clone)]
pub struct Tree {
    ppid: HashMap<u32, u32>,
    children: HashMap<u32, Vec<u32>>,
}

impl Tree {
    #[cfg(windows)]
    pub fn clear(&mut self) {
        self.ppid.clear();
        self.children.clear();
    }

    pub fn insert(&mut self, pid: u32, parent: u32) {
        self.ppid.insert(pid, parent);
        self.children.entry(parent).or_default().push(pid);
    }

    pub fn show(&mut self, owner: u32, pids: &[u32]) {
        self.children.insert(owner, pids.iter().copied().filter(|p| *p != owner).collect());
    }

    pub fn pids(&self) -> impl Iterator<Item = u32> + '_ {
        self.ppid.keys().copied()
    }

    pub fn parent(&self, pid: u32) -> Option<u32> {
        self.ppid.get(&pid).copied()
    }

    pub fn descendants(&self, pid: u32) -> Vec<(u32, usize)> {
        let mut out = Vec::new();
        let mut seen = HashSet::from([pid]);
        let mut frontier = vec![pid];
        let mut depth = 0;
        while !frontier.is_empty() && depth < 32 {
            depth += 1;
            let mut next = Vec::new();
            for p in &frontier {
                for &c in self.children.get(p).into_iter().flatten() {
                    if self.ppid.contains_key(&c) && seen.insert(c) {
                        out.push((c, depth));
                        next.push(c);
                    }
                }
            }
            frontier = next;
        }
        out
    }
}

pub trait Procs {
    const TITLE_HINTS: bool;

    fn tree(&self) -> &Tree;
    fn name(&self, pid: u32) -> String;
    fn comm(&self, pid: u32) -> String {
        self.name(pid)
    }
    fn exe(&self, pid: u32) -> Option<PathBuf>;
    fn cwd(&self, pid: u32) -> Option<PathBuf>;
    fn cmdline(&self, pid: u32) -> Vec<String>;
    /// Where editors keep their data.
    fn config_dirs(&self) -> Vec<PathBuf> {
        vscode::config_dirs()
    }
    /// The terminal device the process runs on, where the system can tell.
    #[cfg(unix)]
    fn tty(&self, _pid: u32) -> Option<u64> {
        None
    }
    /// The local port of the process's TCP connection, where the system can tell.
    fn local_port(&self, _pid: u32) -> Option<u16> {
        None
    }
    /// The session on a machine in remotes.json that the process (ssh or mosh-client) shows.
    fn session(&self, pid: u32) -> Option<remote::Session> {
        remote::session(self, pid)
    }
    /// What the session shows, as its machine last answered.
    fn remote(&self, s: &remote::Session) -> Answer {
        remote::shown(s)
    }
    /// The folder the OpenCode terminal app was moved to since it started.
    fn tui_folder(&self, tui: u32) -> Option<PathBuf> {
        opencode_tui_folder(tui)
    }
    /// The ssh-agent in the process's environment, where the system can tell.
    fn agent_socket(&self, _pid: u32) -> Option<String> {
        None
    }
    fn env_var(&self, _pid: u32, _name: &str) -> Option<String> {
        None
    }
    /// False for an elevated process on Windows, whose variables can't be told from ones that aren't set.
    fn env_readable(&self, _pid: u32) -> bool {
        true
    }
    fn created_ms(&self, _pid: u32) -> Option<i64> {
        None
    }
    fn wsl_distros(&self) -> Distros {
        wsl::installed()
    }
    fn wsl(&self, target: &wsl::Target) -> Option<wsl::Shown> {
        wsl::shown(target)
    }
    /// Whether the last keystroke went to the terminal device, where the system can tell.
    #[cfg(unix)]
    fn typed_into(&self, _tty: u64) -> bool {
        true
    }
}

fn is_agent_cli<P: Procs>(p: &P, pid: u32) -> bool {
    let (name, comm) = (p.name(pid), p.comm(pid));
    if name.starts_with("python") || name == "hermes" || comm == "hermes" {
        let args = p.cmdline(pid);
        // The Hermes CLI starts its gateway as its own child, running in the Hermes install folder.
        if args.windows(2).any(|w| w[0] == "gateway" && w[1] == "run") {
            return false;
        }
        // Hermes's launcher runs its own Python with an inline script that imports hermes_cli.
        if name.starts_with("python") && args.iter().take(4).any(|a| a.contains("hermes_cli")) {
            return true;
        }
    }
    // Amp runs each plugin as its own child, in the folder the plugin is in.
    if (name == "amp" || comm == "amp") && p.cmdline(pid).iter().take(3).any(|a| a.ends_with("plugin-runtime.ts")) {
        return false;
    }
    // OpenCode 2 starts its background server as its own child, running in the home folder.
    if (name == "opencode" || comm == "opencode") && p.cmdline(pid).iter().skip(1).take(3).any(|a| a == "--service") {
        return false;
    }
    if (name == "codex" || comm == "codex") && p.cmdline(pid).iter().skip(1).take(3).any(|a| a == "app-server") {
        return false;
    }
    // A JSON viewer is called fx too; Vercel's fx has a folder of its own.
    if name == "fx" || comm == "fx" {
        return kairos_core::sources::fx::home().is_some_and(|h| h.is_dir());
    }
    if AGENT_CLIS.contains(&comm.as_str()) || AGENT_CLIS.contains(&name.as_str()) {
        return true;
    }
    let mut args = p.cmdline(pid);
    // An agent installed as a `#!/usr/bin/env node` script is `env` for a moment, before node takes the process over.
    if name == "env" {
        let node = args.iter().take(4).position(|a| matches!(a.as_str(), "node" | "bun"));
        args.drain(..node.unwrap_or(args.len()));
    }
    matches!(name.as_str(), "node" | "bun" | "env")
        && args.iter().take(3).any(|a| {
            let a = a.to_lowercase().replace('\\', "/");
            a.contains("claude-code")
                || a.contains("/@openai/codex")
                || a.contains("/opencode-ai/")
                || a.contains("/@earendil-works/pi-coding-agent/")
                || a.contains("/@qwen-code/qwen-code/")
                || a.ends_with("/ui-tui/dist/entry.js")
                || a.ends_with("/hermes_cli/tui_dist/entry.js")
                || Path::new(&a)
                    .file_stem()
                    .is_some_and(|n| n != "fx" && AGENT_CLIS.iter().any(|c| n == *c))
        })
}

/// Whether an agent runs in a session on another machine whose logs `remote` copies from there.
pub fn runs_copied_agent<P: Procs>(p: &P) -> bool {
    p.tree().descendants(remote::ROOT).iter().filter(|&&(c, _)| is_agent_cli(p, c)).any(|&(c, _)| {
        let words = [p.name(c), p.comm(c)].into_iter().chain(p.cmdline(c).into_iter().take(3)).collect::<Vec<_>>();
        ["claude", "codex", "opencode", "agy", "kilo"].iter().any(|a| words.iter().any(|w| w.contains(a)))
    })
}

/// Looks projects up for one classification. Meeting an excluded folder leaves no project behind
/// and makes the whole window `other`, the way a private browser window is recorded.
struct Guard<'a> {
    ex: &'a Exclusions,
    hit: Cell<bool>,
    tested: Cell<Option<Testing>>,
    editor: Cell<Option<&'static str>>,
}

impl Guard<'_> {
    fn project(&self, path: &Path) -> Option<Project> {
        self.project_by(path, project_of)
    }

    fn project_by(&self, path: &Path, lookup: fn(&Path) -> Option<Project>) -> Option<Project> {
        crate::blocked::note(path);
        if self.ex.covers(path) {
            self.hit.set(true);
            return None;
        }
        let project = lookup(path)?;
        if self.ex.covers(&project.root) {
            self.hit.set(true);
            return None;
        }
        Some(project)
    }
}

/// The files and folders an editor was started with.
fn arguments<P: Procs>(p: &P, pid: u32, base: Option<&Path>) -> Vec<PathBuf> {
    let at = |a: &str| base.map_or_else(|| PathBuf::from(a), |b| b.join(a));
    let args = p.cmdline(pid);
    // On Linux Chromium joins its command line into one argument, so a path with spaces is in pieces there.
    if let [line] = args.as_slice() {
        let words: Vec<&str> = line.split(' ').collect();
        let mut out = Vec::new();
        let mut i = 1;
        while i < words.len() {
            let longest = (i + 1..=words.len()).rev().map(|end| (end, words[i..end].join(" "))).find(|(_, a)| !a.is_empty() && !a.starts_with('-') && at(a).exists());
            match longest {
                Some((end, a)) => {
                    out.push(at(&a));
                    i = end;
                }
                None => i += 1,
            }
        }
        return out;
    }
    args.iter().skip(1).filter(|a| !a.starts_with('-')).map(|a| at(a)).filter(|path| path.exists()).collect()
}

fn editor_project<P: Procs>(p: &P, pid: u32, g: &Guard) -> Option<Project> {
    let base = p.cwd(pid);
    if let Some(proj) = arguments(p, pid, base.as_deref()).iter().find_map(|path| g.project(path)) {
        return Some(proj);
    }
    base.as_deref()
        .and_then(|b| g.project(b))
        .or_else(|| p.tree().descendants(pid).into_iter().find_map(|(d, _)| p.cwd(d).and_then(|c| g.project(&c))))
}

/// The project of an editor's window. One whose folder is somewhere else gets none from where the editor was started.
fn window_project<P: Procs>(p: &P, pid: u32, title: &str, g: &Guard) -> Option<Project> {
    match window_machine(title) {
        None => shown_project(p, pid, title, g),
        // A dev container's folder is usually one here, so a name that matches is it.
        machine => titled_project(p, pid, title, g).filter(|_| machine == Some(DEV_CONTAINER)),
    }
}

/// The project a window's title names, or else the one its editor was started in. A title naming a folder that can't be
/// told for sure (two with that name, one that is gone or on another machine) gives none.
fn shown_project<P: Procs>(p: &P, pid: u32, title: &str, g: &Guard) -> Option<Project> {
    if let Some(proj) = titled_project(p, pid, title, g) {
        return Some(proj);
    }
    let listed = if vscode::is_titled(title) && !has_own_store(p, pid) { vscode::folders(title, &p.config_dirs()) } else { Vec::new() };
    if listed.iter().flatten().any(|f| g.ex.covers(f)) {
        g.hit.set(true);
        return None;
    }
    match listed.as_slice() {
        [] => editor_project(p, pid, g),
        [Some(folder)] if folder.is_dir() => g.project(folder).or_else(|| editor_project(p, pid, g)),
        _ => None,
    }
}

/// Whether VS Code was told to keep its data somewhere else, or is a portable one with a `data` folder next to it.
fn has_own_store<P: Procs>(p: &P, pid: u32) -> bool {
    p.cmdline(pid).iter().any(|a| a.contains("--user-data-dir"))
        || ["VSCODE_PORTABLE", "VSCODE_APPDATA"].iter().any(|v| p.env_var(pid, v).is_some())
        || p.exe(pid).is_some_and(|e| e.with_file_name("data").is_dir())
}

const DEV_CONTAINER: &str = "Dev Container";

/// What VS Code and the editors built on it name after the folder when it's on another machine or in WSL: "proj [WSL:
/// Ubuntu-24.04]".
fn window_machine(title: &str) -> Option<&'static str> {
    let title = title.replace(" \u{2014} ", " - ");
    let label = title.split(" - ").find_map(|part| part.trim().strip_suffix(']')?.rsplit_once(" [")?.1.split_once(": "))?.0;
    ["WSL", "SSH", "Tunnel", "Codespaces", DEV_CONTAINER].into_iter().find(|kind| *kind == label)
}

// One editor process can show several folders, a window each, and the process only says where it started. A window's title
// names its folder, so of the folders the editor, its arguments and the processes it started (terminals, language servers)
// are in, the project the title names, if exactly one, is the window's. A title naming an excluded folder makes the
// window excluded, even with nothing running in that folder.
fn titled_project<P: Procs>(p: &P, pid: u32, title: &str, g: &Guard) -> Option<Project> {
    let names = title_names(title);
    let named = |path: &Path| path.file_name().is_some_and(|n| names.iter().any(|t| t.eq_ignore_ascii_case(&n.to_string_lossy())));
    if g.ex.roots.iter().any(|r| named(r)) {
        g.hit.set(true);
        return None;
    }
    let base = p.cwd(pid);
    let args = arguments(p, pid, base.as_deref());
    let dirs = args.into_iter().chain(base.clone()).chain(p.tree().descendants(pid).into_iter().filter_map(|(d, _)| p.cwd(d)));
    let mut roots: Vec<PathBuf> = Vec::new();
    for dir in dirs {
        let Some(proj) = project_of(&dir) else { continue };
        if (named(&dir) || named(&proj.root)) && !roots.contains(&proj.root) {
            roots.push(proj.root);
        }
    }
    match roots.as_slice() {
        [one] => g.project(one),
        _ => None,
    }
}

/// Names a window title may give its folder: each part between the separators editors use ("● main.rs - kairos - Visual
/// Studio Code", "kairos – main.rs"), and of a part ending in brackets ("app (Workspace)", "kairos [~/src/kairos]") what
/// comes before them, what is in them and that path's last folder.
fn title_names(title: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut add = |s: &str| {
        let s = s.trim();
        if !s.is_empty() && !out.iter().any(|o| o == s) {
            out.push(s.to_string());
        }
    };
    for part in title.replace(" \u{2014} ", " - ").replace(" \u{2013} ", " - ").split(" - ") {
        let part = part.trim().trim_start_matches(['\u{25cf}', '\u{2022}']).trim();
        add(part);
        let open = match part.chars().last() {
            Some(')') => '(',
            Some(']') => '[',
            _ => continue,
        };
        if let Some(i) = part.rfind(open) {
            let inner = &part[i + 1..part.len() - 1];
            add(&part[..i]);
            add(inner);
            if let Some(last) = Path::new(inner).file_name() {
                add(&last.to_string_lossy());
            }
        }
    }
    out
}

// Only git and project files make a program testing. A folder once opened in an editor would make anything started from it
// (a game, a downloaded app) testing.
fn process_project<P: Procs>(p: &P, pid: u32, g: &Guard) -> Option<Project> {
    let exe = p.exe(pid);
    if let Some(proj) = p.cwd(pid).and_then(|c| g.project_by(&c, project_from_files)).filter(|proj| !tool_folder(&proj.root)) {
        g.tested.set(Some(if is_runtime(p, pid, exe.as_deref()) {
            Testing::Runtime
        } else if exe.as_deref().and_then(Path::parent).and_then(project_from_files).is_some_and(|e| e.id == proj.id) {
            Testing::Program
        } else {
            Testing::Folder
        }));
        return Some(proj);
    }
    let proj = exe.and_then(|e| e.parent().and_then(|d| g.project_by(d, project_from_files))).filter(|proj| own_folder(&proj.root))?;
    g.tested.set(Some(Testing::Program));
    Some(proj)
}

// `go run` builds the program into a go-build folder in the temp folder and runs it from there.
fn is_runtime<P: Procs>(p: &P, pid: u32, exe: Option<&Path>) -> bool {
    is_one_of(RUNTIMES, &p.name(pid))
        || is_one_of(RUNTIMES, &p.comm(pid))
        || exe.is_some_and(|e| e.components().any(|c| c.as_os_str().to_string_lossy().starts_with("go-build")))
}

// A console window is drawn by conhost, a child of the console's first client, and Windows names
// that client (or conhost) as the window's owner: the client and everything under it is the session.
fn terminal_tree<P: Procs>(p: &P, pid: u32, console: bool) -> Vec<(u32, usize)> {
    let client = if is_console_host(&p.name(pid)) { p.tree().parent(pid) } else { console.then_some(pid) };
    let Some(client) = client else {
        return p.tree().descendants(pid);
    };
    let mut all = vec![(client, 1)];
    all.extend(p.tree().descendants(client).into_iter().map(|(c, d)| (c, d + 1)));
    all
}

/// The folder `ada@host: ~/app` names, the title bash and zsh give the window at each prompt in most distros.
pub fn prompt_folder(title: &str) -> Option<(&str, String)> {
    let (user, rest) = console_title(title).split_once('@')?;
    let (host, path) = rest.split_once(':')?;
    let name = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-$".contains(&b));
    if !name(user) || !name(host) {
        return None;
    }
    let home = if user == "root" { "/root".to_string() } else { format!("/home/{user}") };
    let path = path.strip_prefix(' ').unwrap_or(path);
    let folder = match path.strip_prefix('~') {
        Some("") => home,
        Some(rest) if rest.starts_with('/') => format!("{home}{rest}"),
        Some(_) => return None,
        None if path.starts_with('/') => path.to_string(),
        None => return None,
    };
    Some((host, folder))
}

#[derive(Default)]
pub(crate) struct WslArgs {
    user: Option<String>,
    /// The distro by name or id. None is the default one.
    pub(crate) distro: Option<String>,
}

pub(crate) fn parse_wsl_args(cmdline: &[String]) -> Option<WslArgs> {
    let mut out = WslArgs::default();
    // `wsl ~ -d Ubuntu` starts in the home folder, the flags come after it.
    let mut i = if cmdline.get(1).is_some_and(|a| a == "~") { 2 } else { 1 };
    while i < cmdline.len() {
        let a = cmdline[i].as_str();
        if matches!(a, "--" | "-e" | "--exec") || !a.starts_with('-') {
            return Some(out);
        }
        let (flag, inline) = match a.split_once('=') {
            Some((f, v)) => (f, Some(v)),
            None => (a, None),
        };
        let next = |i: &mut usize| -> Option<String> {
            if let Some(v) = inline {
                return Some(v.to_string());
            }
            *i += 1;
            cmdline.get(*i).cloned()
        };
        match flag {
            "-d" | "--distribution" | "--distribution-id" => out.distro = next(&mut i),
            "--cd" | "--shell-type" => {
                let _ = next(&mut i);
            }
            "-u" | "--user" => out.user = next(&mut i),
            "--system" | "--raw" | "--debug-shell" | "--no-launch" => {}
            _ => return None,
        }
        i += 1;
    }
    Some(out)
}

fn is_wsl_management<P: Procs>(p: &P, pid: u32) -> bool {
    if p.name(pid) != "wsl" {
        return false;
    }
    let cmd = p.cmdline(pid);
    !cmd.is_empty() && parse_wsl_args(&cmd).is_none()
}

fn wsl_targets<P: Procs>(p: &P, desc: &[(u32, usize)], distros: &Distros) -> Vec<wsl::Target> {
    let mut out = Vec::new();
    for &(c, _) in desc {
        // Without its WT_SESSION the session asked for could be another window's.
        if p.name(c) != "wslhost" || !p.env_readable(c) {
            continue;
        }
        let Some(distro) = p
            .cmdline(c)
            .windows(2)
            .find(|w| w[0] == "--distro-id")
            .and_then(|w| distros.by_id(&w[1]))
            .map(String::from)
        else {
            continue;
        };
        let mut user = None;
        let mut wt_session = p.env_var(c, "WT_SESSION");
        let mut cur = p.tree().parent(c);
        for _ in 0..8 {
            let Some(up) = cur else { break };
            if p.name(up) == "wsl" {
                if user.is_none() {
                    user = parse_wsl_args(&p.cmdline(up)).and_then(|a| a.user);
                }
                if wt_session.is_none() {
                    wt_session = p.env_var(up, "WT_SESSION");
                }
            }
            cur = p.tree().parent(up);
        }
        out.push(wsl::Target { distro, user, wt_session, created_ms: p.created_ms(c) });
    }
    out
}

/// The distro, host and Linux folder of a WSL shell in this terminal from the title the shell sets.
fn wsl_shell<'a, P: Procs>(p: &P, desc: &[(u32, usize)], title: &'a str, distros: &Distros) -> Option<(String, &'a str, String)> {
    let arg = |pid: u32, flags: &[&str]| p.cmdline(pid).windows(2).find(|w| flags.contains(&w[0].as_str())).map(|w| w[1].clone());
    let of = |name: &'static str| desc.iter().filter(move |&&(c, _)| p.name(c) == name).map(|&(c, _)| c);
    let distro = of("wslhost")
        .find_map(|c| arg(c, &["--distro-id"]).and_then(|id| distros.by_id(&id)))
        .or_else(|| {
            of("wsl").find_map(|c| {
                arg(c, &["-d", "--distribution"])
                    .and_then(|n| distros.by_name(&n))
                    .or_else(|| arg(c, &["--distribution-id"]).and_then(|id| distros.by_id(&id)))
            })
        })
        .or_else(|| distros.default_name())?;
    let (host, folder) = prompt_folder(title)?;
    Some((distro.to_string(), host, folder))
}

fn wsl_folder<P: Procs>(p: &P, desc: &[(u32, usize)], title: &str, distros: &Distros) -> Option<PathBuf> {
    let (distro, host, folder) = wsl_shell(p, desc, title, distros)?;
    let root = distro_root(&distro);
    wsl::own_host(&root, host).then(|| windows_path(&root, &folder)).flatten().filter(|f| f.is_dir())
}

/// The agent CLI the person started, above the helpers it starts as its own children in folders of their own (Codex's
/// app-server daemon on Windows runs in Codex's home): climbs while the parent is an agent CLI too. An agent started
/// from a shell under another agent has that shell as its parent, so it keeps its own folder.
fn started_agent<P: Procs>(p: &P, desc: &[(u32, usize)], mut agent: u32) -> u32 {
    for _ in 0..desc.len() {
        match p.tree().parent(agent) {
            Some(up) if desc.iter().any(|&(c, _)| c == up) && is_agent_cli(p, up) => agent = up,
            _ => break,
        }
    }
    agent
}

/// The `kitten __watch_conf__` and the like that kitty keeps next to a window's shell.
fn is_kitty_helper<P: Procs>(p: &P, pid: u32) -> bool {
    p.name(pid) == "kitten" && p.cmdline(pid).get(1).is_some_and(|a| a.starts_with("__"))
}

fn classify_terminal<P: Procs>(p: &P, pid: u32, console: bool, title: &str, g: &Guard) -> (Class, Option<Project>) {
    let titled_agent = P::TITLE_HINTS && is_agent_title(title);
    let mut desc = terminal_tree(p, pid, console);
    desc.retain(|(c, _)| {
        let name = p.name(*c);
        // A node just started has no command line yet and could be an agent. Until the next look the shell under it counts.
        let starting = matches!(name.as_str(), "node" | "bun") && p.cmdline(*c).is_empty();
        !is_console_host(&name) && !is_one_of(CONEMU_SERVERS, &name) && !is_kitty_helper(p, *c) && !starting
    });
    let agent = desc.iter().filter(|(c, _)| is_agent_cli(p, *c)).max_by_key(|(c, d)| (*d, *c));
    if let Some(&(a, _)) = agent {
        let a = started_agent(p, &desc, a);
        let project = p.cwd(a).and_then(|c| g.project(&c)).or_else(|| moved_tui_folder(p, a, |tui| p.tui_folder(tui)).and_then(|f| g.project(&f)));
        return (Class::AgentTerminal, project);
    }
    // ssh or mosh-client connected to a machine in remotes.json shows a session there: classed by what it runs there, and
    // Other while the machine hasn't answered, never by the local folder ssh was started in. Of several (tabs) it's an
    // agent's, as with several here.
    let sessions = desc.iter().filter_map(|&(c, _)| match p.remote(&p.session(c)?) {
        Answer::Elsewhere => None,
        Answer::Waiting => Some((Class::Other, None)),
        Answer::Shows(there) => Some(classify_terminal(&there, remote::ROOT, false, "", g)),
    });
    if let Some(got) = sessions.max_by_key(|(class, project)| (*class == Class::AgentTerminal, project.is_some())) {
        return got;
    }
    let has_wsl = desc.iter().any(|&(c, _)| p.name(c) == "wslhost" || (p.name(c) == "wsl" && !is_wsl_management(p, c)));
    if has_wsl {
        let distros = p.wsl_distros();
        let targets = wsl_targets(p, &desc, &distros);
        if let [target] = targets.as_slice() {
            if let Some(shown) = p.wsl(target).filter(|s| !s.is_empty()) {
                return classify_terminal(&shown, wsl::ROOT, false, "", g);
            }
        }
        if titled_agent {
            return (Class::AgentTerminal, None);
        }
        if let Some(proj) = wsl_folder(p, &desc, title, &distros).and_then(|f| g.project(&f)) {
            return (Class::Terminal, Some(proj));
        }
        return (Class::Other, None);
    }
    let deepest = desc.iter().max_by_key(|(c, d)| (*d, *c)).map(|&(c, _)| c);
    if titled_agent {
        return (Class::AgentTerminal, deepest.and_then(|d| p.cwd(d)).and_then(|c| g.project(&c)));
    }
    let Some(deep) = deepest else {
        return (Class::Other, None);
    };
    let name = p.name(deep);
    if is_one_of(SHELLS, &name) || is_one_of(SHELLS, &p.comm(deep)) {
        return match p.cwd(deep).and_then(|c| g.project(&c)) {
            Some(proj) => (Class::Terminal, Some(proj)),
            None => (Class::Other, None),
        };
    }
    if is_editor(p, &name, "", deep) {
        g.editor.set(listed_editor(&name, ""));
        return (Class::Editor, editor_project(p, deep, g));
    }
    match process_project(p, deep, g) {
        Some(proj) => (Class::Testing, Some(proj)),
        None => (Class::Other, None),
    }
}

#[cfg(test)]
pub fn classify_terminal_for_test<P: Procs>(p: &P, pid: u32) -> (Class, Option<Project>) {
    let ex = Exclusions::default();
    classify_terminal(p, pid, false, "", &Guard { ex: &ex, hit: Cell::new(false), tested: Cell::new(None), editor: Cell::new(None) })
}

struct GodotRun {
    manager: bool,
    editor: bool,
    path: Option<PathBuf>,
    file: Option<PathBuf>,
    cwd: Option<PathBuf>,
}

fn godot_run<P: Procs>(p: &P, pid: u32, args: &[String]) -> GodotRun {
    let cwd = p.cwd(pid);
    let resolve = |raw: &str| match &cwd {
        Some(b) => b.join(raw),
        None => PathBuf::from(raw),
    };
    let mut run = GodotRun { manager: false, editor: false, path: None, file: None, cwd: None };
    let mut it = args.iter().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--project-manager" | "-p" => run.manager = true,
            "--editor" | "-e" => run.editor = true,
            "--path" => {
                if let Some(v) = it.next() {
                    run.path = Some(resolve(v));
                }
            }
            s if s.starts_with("--path=") => {
                run.path = Some(resolve(&s["--path=".len()..]));
            }
            s if !s.starts_with('-') => {
                let p = resolve(s);
                if p.file_name().is_some_and(|n| n.eq_ignore_ascii_case("project.godot")) {
                    run.file = p.parent().map(Path::to_path_buf);
                }
            }
            _ => {}
        }
    }
    run.cwd = cwd;
    run
}

/// Whether a running Godot has the project at `dir` open, its editor or a game run from it. Godot writes the settings
/// it loaded back to project.godot, so Kairos changes that file only while none does. A Godot whose command line
/// can't be read counts as having it open.
pub fn godot_holds<P: Procs>(p: &P, dir: &Path) -> bool {
    let want = dir.canonicalize().ok();
    let same = |d: &Path| d == dir || (want.is_some() && d.canonicalize().ok() == want);
    p.tree().pids().filter(|&pid| is_godot(&p.name(pid), "")).any(|pid| {
        let args = p.cmdline(pid);
        if args.is_empty() {
            return true;
        }
        let run = godot_run(p, pid, &args);
        !run.manager && [run.file, run.path, run.cwd].iter().flatten().any(|d| same(d))
    })
}

fn godot_editor_dir<P: Procs>(p: &P, pid: u32, g: &Guard) -> Option<PathBuf> {
    let run = godot_run(p, pid, &p.cmdline(pid));
    if run.manager {
        return None;
    }
    // Godot moves into the project folder it's given, so a relative --path no longer resolves from its folder.
    let dir = if let Some(d) = run.file {
        d
    } else if run.editor {
        run.path.filter(|d| d.join("project.godot").is_file()).or(run.cwd)?
    } else {
        return None;
    };
    if !dir.join("project.godot").is_file() || g.ex.covers(&dir) || tool_folder(&dir) {
        return None;
    }
    if project_of(&dir).is_some_and(|proj| g.ex.covers(&proj.root)) {
        return None;
    }
    Some(dir)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Classified {
    pub class: Class,
    pub project: Option<Project>,
    pub app: String,
    pub testing: Option<Testing>,
    pub terminal: Terminal,
    pub godot_project: Option<PathBuf>,
    /// For an editor with no project, its name in `EDITORS`.
    pub editor: Option<&'static str>,
    /// What it runs or shows is in a folder `kairos exclude` keeps out.
    pub excluded: bool,
}

pub fn classify_with<P: Procs>(p: &P, pid: u32, wclass: &str, title: &str, terminal: Terminal, ex: &Exclusions) -> Classified {
    let app = p.name(pid);
    let g = Guard { ex, hit: Cell::new(false), tested: Cell::new(None), editor: Cell::new(None) };
    let (class, project) = classify_parts(p, pid, &app, wclass, title, terminal == Terminal::Yes, &g);
    if g.hit.get() {
        return Classified { class: Class::Other, project: None, app, testing: None, terminal, godot_project: None, editor: None, excluded: true };
    }
    let testing = if class == Class::Testing { g.tested.get() } else { None };
    // By program name only: `godot_holds` finds Godot by name, so a Godot it can't find must not get the addon.
    let godot_project = (class == Class::Editor && is_godot(&app, "")).then(|| godot_editor_dir(p, pid, &g)).flatten();
    // A terminal's own name and class are never an editor's, so the one running in it comes first.
    let editor = (class == Class::Editor && project.is_none()).then(|| g.editor.get().or_else(|| listed_editor(&app, wclass))).flatten();
    Classified { class, project, app, testing, terminal, godot_project, editor, excluded: false }
}

fn classify_parts<P: Procs>(p: &P, pid: u32, name: &str, wclass: &str, title: &str, terminal: bool, g: &Guard) -> (Class, Option<Project>) {
    let console = wclass == CONSOLE_WINDOW;
    let wclass = wclass.to_lowercase();
    if terminal {
        return classify_terminal(p, pid, console, title, g);
    }
    if is_browser(name, &wclass) {
        return (Class::BrowserUnknown, None);
    }
    if is_agent_app(name, &wclass) || name == "claude" {
        if is_one_of(T3_CODE, name) || is_one_of(T3_CODE, &wclass) {
            let projects = t3_projects(title);
            match t3code::titled(title, &projects) {
                Titled::Folder(folder) => return (Class::AgentApp, g.project(folder)),
                Titled::Elsewhere(folder) => {
                    // Not this project, but an excluded name stays out whichever device it is on.
                    let _ = g.project(folder);
                    return (Class::AgentApp, None);
                }
                Titled::Unknown => {}
            }
            // The processes it started are every thread's agents, so they don't say which project is open, nor that it is an
            // excluded one.
            return (Class::AgentApp, titled_project(p, pid, title, g));
        }
        if is_opencode_desktop(name, &wclass) {
            return (Class::AgentApp, opencode::desktop_folder(&opencode::desktop_dirs()).and_then(|f| g.project(&f)));
        }
        if agent_app(name, &wclass) == Some(App::AntigravityApp) {
            if let Some(folder) = antigravity::desktop_folder(title) {
                return (Class::AgentApp, g.project(&folder));
            }
            // The launch folder can still rule out an excluded window. It doesn't identify the open chat.
            if !g.ex.roots.is_empty() {
                let _ = titled_project(p, pid, title, g).or_else(|| editor_project(p, pid, g));
            }
            return (Class::AgentApp, None);
        }
        if is_amp_app(name, &wclass) {
            // Its window has every thread, and the runner it starts works in all their folders.
            return (Class::AgentApp, None);
        }
        return (Class::AgentApp, shown_project(p, pid, title, g));
    }
    if is_editor(p, name, &wclass, pid) {
        return (Class::Editor, window_project(p, pid, title, g));
    }
    match process_project(p, pid, g) {
        Some(proj) => (Class::Testing, Some(proj)),
        None => (Class::Other, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        tree: Tree,
        procs: HashMap<u32, (&'static str, Option<PathBuf>, Vec<String>)>,
        exes: HashMap<u32, PathBuf>,
        envs: HashMap<(u32, &'static str), String>,
        created: HashMap<u32, i64>,
        elevated: Vec<u32>,
        distros: Distros,
        wsl_shown: HashMap<String, wsl::Shown>,
        config: Vec<PathBuf>,
        // Terminal devices are unix-only.
        #[cfg_attr(windows, allow(dead_code))]
        ttys: HashMap<u32, u64>,
        #[cfg_attr(windows, allow(dead_code))]
        untyped: Vec<u64>,
    }

    impl Fake {
        fn new(list: &[(u32, u32, &'static str)]) -> Fake {
            let mut f = Fake {
                tree: Tree::default(),
                procs: HashMap::new(),
                exes: HashMap::new(),
                envs: HashMap::new(),
                created: HashMap::new(),
                elevated: Vec::new(),
                distros: Distros::default(),
                wsl_shown: HashMap::new(),
                config: Vec::new(),
                ttys: HashMap::new(),
                untyped: Vec::new(),
            };
            for &(pid, ppid, name) in list {
                f.tree.insert(pid, ppid);
                f.procs.insert(pid, (name, None, Vec::new()));
            }
            f
        }

        fn cwd(mut self, pid: u32, dir: &Path) -> Fake {
            self.procs.get_mut(&pid).unwrap().1 = Some(dir.to_path_buf());
            self
        }

        fn exe(mut self, pid: u32, file: &Path) -> Fake {
            self.exes.insert(pid, file.to_path_buf());
            self
        }

        fn env(mut self, pid: u32, key: &'static str, val: &str) -> Fake {
            self.envs.insert((pid, key), val.to_string());
            self
        }

        fn created_ms(mut self, pid: u32, ms: i64) -> Fake {
            self.created.insert(pid, ms);
            self
        }

        fn elevated(mut self, pid: u32) -> Fake {
            self.elevated.push(pid);
            self
        }

        fn distros(mut self, d: Distros) -> Fake {
            self.distros = d;
            self
        }

        fn wsl(mut self, key: &str, shown: wsl::Shown) -> Fake {
            self.wsl_shown.insert(key.to_string(), shown);
            self
        }

        fn config(mut self, dir: &Path) -> Fake {
            self.config = vec![dir.to_path_buf()];
            self
        }

        #[cfg_attr(windows, allow(dead_code))]
        fn tty(mut self, pid: u32, dev: u64) -> Fake {
            self.ttys.insert(pid, dev);
            self
        }

        fn args(mut self, pid: u32, args: &[&str]) -> Fake {
            self.procs.get_mut(&pid).unwrap().2 = args.iter().map(|a| a.to_string()).collect();
            self
        }
    }

    impl Procs for Fake {
        const TITLE_HINTS: bool = true;

        fn tree(&self) -> &Tree {
            &self.tree
        }

        fn name(&self, pid: u32) -> String {
            self.procs.get(&pid).map(|p| normalize(p.0)).unwrap_or_default()
        }

        fn exe(&self, pid: u32) -> Option<PathBuf> {
            self.exes.get(&pid).cloned()
        }

        fn cwd(&self, pid: u32) -> Option<PathBuf> {
            self.procs.get(&pid).and_then(|p| p.1.clone())
        }

        fn cmdline(&self, pid: u32) -> Vec<String> {
            self.procs.get(&pid).map(|p| p.2.clone()).unwrap_or_default()
        }

        fn config_dirs(&self) -> Vec<PathBuf> {
            self.config.clone()
        }

        fn env_var(&self, pid: u32, name: &str) -> Option<String> {
            self.envs.iter().find(|((p, k), _)| *p == pid && *k == name).map(|(_, v)| v.clone())
        }

        fn env_readable(&self, pid: u32) -> bool {
            !self.elevated.contains(&pid)
        }

        fn created_ms(&self, pid: u32) -> Option<i64> {
            self.created.get(&pid).copied()
        }

        fn wsl_distros(&self) -> Distros {
            self.distros.clone()
        }

        fn wsl(&self, target: &wsl::Target) -> Option<wsl::Shown> {
            let key = target.wt_session.as_deref().unwrap_or(&target.distro);
            self.wsl_shown.get(key).cloned()
        }

        #[cfg(unix)]
        fn tty(&self, pid: u32) -> Option<u64> {
            self.ttys.get(&pid).copied()
        }

        #[cfg(unix)]
        fn typed_into(&self, tty: u64) -> bool {
            !self.untyped.contains(&tty)
        }
    }

    fn classify_ex<P: Procs>(p: &P, pid: u32, wclass: &str, title: &str, ex: &Exclusions) -> Classified {
        super::classify_with(p, pid, wclass, title, terminal_window(p, pid, wclass), ex)
    }

    fn classify_with<P: Procs>(p: &P, pid: u32, wclass: &str, title: &str) -> Classified {
        classify_ex(p, pid, wclass, title, &Exclusions::default())
    }

    fn class_of(f: &Fake, pid: u32, title: &str) -> Class {
        classify_with(f, pid, "", title).class
    }

    // The temp folder is where tools keep their files, so a test project there would not be a project.
    fn scratch() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(2).unwrap().join("target")
    }

    fn repo(tag: &str) -> PathBuf {
        let dir = scratch().join(format!("kairos-classify-{tag}-{}", std::process::id())).join("proj");
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        dir
    }

    #[test]
    fn agent_apps_are_matched_by_exe_or_window_class() {
        assert!(is_agent_app("antigravity", ""));
        assert!(is_agent_app("electron", "com.anthropic.claude"));
        assert!(is_agent_app("", "claude"));
        assert!(is_agent_app("claude-desktop", ""));
        assert!(is_agent_app("t3code", ""));
        assert!(is_agent_app("electron", "com.t3tools.t3code"));
        assert!(is_agent_app(&normalize("T3 Code (Beta).exe"), ""));
        assert!(is_agent_app(&normalize("T3 Code.exe"), ""));
        assert!(is_agent_app(&normalize("Codex.exe"), ""));
        assert!(is_agent_app("codex", "com.openai.codex"));
        assert!(is_agent_app("ai.opencode", "ai.opencode.desktop"));
        assert!(is_agent_app("electron", "ai.opencode.desktop"));
        assert!(is_agent_app(&normalize("OpenCode.exe"), ""));
        assert!(!is_agent_app("claude", "kitty"));
        assert!(!is_agent_app("code", "code"));
    }

    #[test]
    fn a_tui_started_outside_a_project_takes_its_sessions_folder_when_it_is_the_only_one() {
        let moved = |_| Some(PathBuf::from("/w/p"));
        let one = Fake::new(&[(10, 1, "kitty"), (11, 10, "zsh"), (12, 11, "opencode"), (13, 12, "opencode")])
            .args(12, &["opencode"])
            .args(13, &["opencode", "serve", "--service"]);
        assert_eq!(moved_tui_folder(&one, 12, |tui| (tui == 12).then(|| PathBuf::from("/w/p"))), moved(0));
        assert_eq!(moved_tui_folder(&one, 13, moved), None, "the server isn't a TUI");
        let left = Fake::new(&[(10, 1, "kitty"), (11, 10, "zsh"), (12, 11, "opencode"), (30, 1, "opencode")])
            .args(12, &["opencode"])
            .args(30, &["opencode", "serve", "--service"]);
        assert_eq!(moved_tui_folder(&left, 12, |tui| (tui == 12).then(|| PathBuf::from("/w/p"))), moved(0), "a server an earlier TUI left running");
        let two = Fake::new(&[(10, 1, "kitty"), (11, 10, "zsh"), (12, 11, "opencode"), (20, 1, "kitty"), (21, 20, "zsh"), (22, 21, "opencode")])
            .args(12, &["opencode"])
            .args(22, &["opencode"]);
        assert_eq!(moved_tui_folder(&two, 12, moved), None, "two TUIs");
        let claude = Fake::new(&[(10, 1, "kitty"), (11, 10, "zsh"), (12, 11, "claude")]).args(12, &["claude"]);
        assert_eq!(moved_tui_folder(&claude, 12, moved), None);
        let npm = Fake::new(&[(10, 1, "kitty"), (11, 10, "zsh"), (12, 11, "node"), (13, 12, "opencode.exe"), (14, 13, "opencode.exe")])
            .args(12, &["node", r"C:\Users\a\AppData\Roaming\npm\node_modules\opencode-ai\bin\opencode"])
            .args(13, &["opencode"])
            .args(14, &["opencode", "serve", "--service"]);
        for agent in [12, 13] {
            assert_eq!(moved_tui_folder(&npm, agent, |tui| (tui == 12).then(|| PathBuf::from("/w/p"))), moved(0), "npm's node script and the binary it starts are one TUI");
        }
        let served = Fake::new(&[(10, 1, "kitty"), (11, 10, "zsh"), (12, 11, "opencode"), (30, 1, "opencode")])
            .args(12, &["opencode"])
            .args(30, &["opencode", "serve", "--port", "4096"]);
        assert_eq!(moved_tui_folder(&served, 12, moved), None, "another client's prompts land in the same database");
    }

    #[test]
    fn the_antigravity_ide_is_an_editor_and_the_app_an_agent_app() {
        for (name, wclass) in [("electron", "com.google.antigravity-ide"), (&normalize("Antigravity IDE.exe") as &str, ""), ("antigravity-ide", "")] {
            assert!(is_editor_app(name, wclass) && !is_agent_app(name, wclass), "{name} {wclass}");
        }
        assert!(is_agent_app("antigravity", "") && !is_editor_app("antigravity", ""));
        assert!(is_agent_app("electron", "com.google.antigravity") && !is_editor_app("electron", "com.google.antigravity"));
    }

    #[test]
    fn terminals_and_editors_are_rechecked_often() {
        assert!(runs_children("windowsterminal", "CASCADIA_HOSTING_WINDOW_CLASS"));
        assert!(runs_children("powershell", CONSOLE_WINDOW));
        assert!(runs_children("", "com.googlecode.iterm2"));
        assert!(runs_children("code", "Chrome_WidgetWin_1"));
        assert!(runs_children("java", "jetbrains-idea"));
        assert!(!runs_children("firefox", "MozillaWindowClass"));
        assert!(!runs_children("robot-app", "WindowsForms10.Window.8.app.0.1"));
    }

    #[test]
    fn names_are_lowercased_and_lose_exe() {
        assert_eq!(normalize("WindowsTerminal.exe"), "windowsterminal");
        assert_eq!(normalize("Code.EXE"), "code");
        assert_eq!(normalize("notepad++.exe"), "notepad++");
        assert_eq!(normalize("kitty"), "kitty");
    }

    #[test]
    fn windows_terminal_running_claude_is_agent_terminal() {
        let dir = repo("agent");
        let f = Fake::new(&[
            (10, 1, "WindowsTerminal.exe"),
            (11, 10, "OpenConsole.exe"),
            (12, 11, "pwsh.exe"),
            (13, 12, "claude.exe"),
            (14, 13, "conhost.exe"),
        ])
        .cwd(12, Path::new("C:\\nowhere"))
        .cwd(13, &dir);
        let Classified { class, project, .. } = classify_with(&f, 10, "", "pwsh");
        assert_eq!(class, Class::AgentTerminal);
        assert_eq!(project.unwrap().id, "proj");
    }

    #[test]
    fn conemu_is_a_terminal_with_the_folder_of_what_its_tab_runs() {
        let dir = repo("conemu");
        let tab = |list: &[(u32, u32, &'static str)]| {
            let tree = [&[(10, 1, "ConEmu64.exe"), (11, 10, "ConEmuC64.exe"), (12, 11, "conhost.exe")], list].concat();
            tree.iter().fold(Fake::new(&tree), |f, &(pid, ..)| if pid == 10 { f } else { f.cwd(pid, &dir) })
        };
        let of = |f: &Fake| {
            let c = classify_with(f, 10, "", "cmd");
            (c.class, c.project.map(|p| p.id))
        };
        let proj = Some("proj".to_string());
        assert_eq!(of(&tab(&[(13, 11, "cmd.exe"), (14, 13, "opencode.exe")])), (Class::AgentTerminal, proj.clone()));
        assert_eq!(of(&tab(&[(13, 11, "cmd.exe")])), (Class::Terminal, proj));
        assert_eq!(of(&tab(&[])), (Class::Other, None), "the shell quit and ConEmu waits for a key to close the tab");
    }

    #[test]
    fn every_agent_cli_with_a_reader_counts() {
        for cli in ["claude", "codex.exe", "opencode", "agy", "agy.exe", "gemini", "qwen", "kilo", "copilot", "pi", "pi.exe", "hermes.exe", "amp", "amp.exe", "freebuff", "freebuff.exe"] {
            let f = Fake::new(&[(10, 1, "kitty"), (12, 10, "bash"), (13, 12, cli)]);
            assert_eq!(class_of(&f, 10, ""), Class::AgentTerminal, "{cli}");
        }
    }

    #[test]
    fn fx_counts_only_with_its_folder() {
        let home = std::env::temp_dir().join(format!("kairos-fx-home-{}", std::process::id()));
        let f = Fake::new(&[(10, 1, "kitty"), (12, 10, "bash"), (13, 12, "fx")]);
        std::env::set_var("FX_HOME", &home);
        assert_ne!(class_of(&f, 10, ""), Class::AgentTerminal, "a JSON viewer");
        std::fs::create_dir_all(&home).unwrap();
        assert_eq!(class_of(&f, 10, ""), Class::AgentTerminal);
        std::fs::remove_dir_all(&home).unwrap();
        std::env::remove_var("FX_HOME");
        let npm = Fake::new(&[(10, 1, "kitty"), (12, 10, "bash"), (13, 12, "node")]).args(13, &["node", "/usr/local/bin/fx", "data.json"]);
        assert_ne!(class_of(&npm, 10, ""), Class::AgentTerminal);
        assert!(!is_agent_title("fx data.json") && !is_agent_title("firefox"));
    }

    #[test]
    fn hermes_runs_as_its_own_python() {
        let script = "import os, re, sys\nsys.path.insert(0, '/home/a/.hermes/hermes-agent')\nfrom hermes_cli.main import main\nsys.exit(main())";
        let f = Fake::new(&[(10, 1, "kitty"), (12, 10, "bash"), (13, 12, "python3")])
            .args(13, &["/home/a/.hermes/tools/hermes-agent/bin/python3", "-I", "-c", script, "chat"]);
        assert_eq!(class_of(&f, 10, ""), Class::AgentTerminal);
        let f = Fake::new(&[(10, 1, "kitty"), (12, 10, "bash"), (13, 12, "python3")]).args(13, &["python3", "manage.py", "runserver"]);
        assert_ne!(class_of(&f, 10, ""), Class::AgentTerminal);
        assert!(is_agent_app("hermes", "") && is_agent_app("hermes-canary", ""));
    }

    #[test]
    fn hermes_gateway_under_the_cli_does_not_move_the_project() {
        let dir = repo("hermes");
        let install = repo("hermes-install");
        let f = Fake::new(&[(10, 1, "kitty"), (12, 10, "bash"), (13, 12, "hermes"), (14, 13, "python3.14")])
            .cwd(13, &dir)
            .args(13, &["/home/a/.hermes/tools/python-3.14/bin/python3", "-I", "-c", "from hermes_cli.main import main"])
            .cwd(14, &install)
            .args(14, &["/home/a/.hermes/tools/python-3.14/bin/python3", "-m", "hermes_cli.main", "--profile", "default", "gateway", "run", "--quiet", "--idle-exit"]);
        let Classified { class, project, .. } = classify_with(&f, 10, "", "");
        assert_eq!(class, Class::AgentTerminal);
        assert_eq!(project.unwrap().root, dir);
    }

    #[test]
    fn an_amp_plugin_under_the_cli_does_not_move_the_project() {
        let dir = repo("amp");
        let plugins = repo("amp-plugins");
        let f = Fake::new(&[(10, 1, "kitty"), (12, 10, "bash"), (13, 12, "amp"), (14, 13, "amp")])
            .cwd(13, &dir)
            .args(13, &["amp", "-m", "low"])
            .cwd(14, &plugins)
            .args(14, &["/home/a/.amp/bin/amp", "run", "/tmp/amp-plugin-runtime-2oheEi/plugin-runtime.ts", "/home/a/.config/amp/plugins/kairos.ts"]);
        let Classified { class, project, .. } = classify_with(&f, 10, "", "");
        assert_eq!(class, Class::AgentTerminal);
        assert_eq!(project.unwrap().root, dir);
    }

    #[test]
    fn the_opencode_server_under_the_cli_does_not_move_the_project() {
        let dir = repo("opencode");
        let home = repo("opencode-home");
        let f = Fake::new(&[(10, 1, "kitty"), (12, 10, "bash"), (13, 12, "opencode"), (14, 13, "opencode")])
            .cwd(13, &dir)
            .args(13, &["/home/a/.opencode/bin/opencode"])
            .cwd(14, &home)
            .args(14, &["/home/a/.opencode/bin/opencode", "serve", "--service"]);
        let Classified { class, project, .. } = classify_with(&f, 10, "", "");
        assert_eq!(class, Class::AgentTerminal);
        assert_eq!(project.unwrap().root, dir);
    }

    #[test]
    fn the_codex_daemon_under_the_cli_does_not_move_the_project() {
        let dir = repo("codex");
        let workdir = scratch().join(format!("kairos-classify-codex-home-{}", std::process::id())).join("app-server-daemon").join("workdir");
        std::fs::create_dir_all(&workdir).unwrap();
        let codex_js = "C:\\Users\\a\\AppData\\Roaming\\npm\\node_modules\\@openai\\codex\\bin\\codex.js";
        let f = Fake::new(&[(10, 1, "WindowsTerminal.exe"), (11, 10, "OpenConsole.exe"), (12, 10, "pwsh.exe"), (13, 12, "node.exe"), (14, 13, "codex.exe"), (15, 14, "codex.exe")])
            .cwd(13, &dir)
            .args(13, &["node.exe", codex_js])
            .cwd(14, &dir)
            .args(14, &["codex.exe"])
            .cwd(15, &workdir)
            .args(15, &["codex.exe", "app-server", "--listen", "unix://", "--managed-daemon"]);
        let Classified { class, project, .. } = classify_with(&f, 10, "", "");
        assert_eq!(class, Class::AgentTerminal);
        assert_eq!(project.unwrap().root, dir);
    }

    #[test]
    fn an_agent_started_from_a_shell_under_another_agent_keeps_its_folder() {
        let (outer, inner) = (repo("outer-agent"), repo("inner-agent"));
        let f = Fake::new(&[(10, 1, "kitty"), (11, 10, "zsh"), (12, 11, "claude"), (13, 12, "bash"), (14, 13, "codex")])
            .cwd(12, &outer)
            .args(12, &["claude"])
            .cwd(14, &inner)
            .args(14, &["codex"]);
        assert_eq!(classify_with(&f, 10, "", "").project.unwrap().root, inner);
    }

    #[test]
    fn agent_titles() {
        assert!(is_agent_title("π - kairos") && is_agent_title("✳ Fix the parser") && is_agent_title("opencode"));
        assert!(!is_agent_title("pip install requests") && !is_agent_title("api-server: bash") && !is_agent_title("pi@raspberrypi: ~"));
        assert!(!is_agent_title("xampp control panel") && !is_agent_title("vim example.py"));
    }

    #[test]
    fn node_running_an_agent_cli_counts() {
        for script in ["C:\\Users\\a\\AppData\\Roaming\\npm\\node_modules\\@anthropic-ai\\claude-code\\cli.js",
            "C:\\Users\\a\\AppData\\Roaming\\npm\\node_modules\\@openai\\codex\\bin\\codex.js",
            "C:\\Users\\a\\AppData\\Roaming\\npm\\node_modules\\opencode-ai\\bin\\opencode",
            "C:\\Users\\a\\.pi\\agent\\install\\releases\\1.6.0\\node_modules\\@earendil-works\\pi-coding-agent\\dist\\bundle\\cli.js",
            "C:\\Users\\a\\AppData\\Roaming\\npm\\node_modules\\@qwen-code\\qwen-code\\cli.js",
            "C:\\Users\\a\\AppData\\Local\\hermes\\hermes-agent\\ui-tui\\dist\\entry.js"]
        {
            let f = Fake::new(&[(10, 1, "WindowsTerminal.exe"), (12, 10, "cmd.exe"), (13, 12, "node.exe")])
                .args(13, &["node.exe", script]);
            assert_eq!(class_of(&f, 10, ""), Class::AgentTerminal, "{script}");
        }
        let f = Fake::new(&[(10, 1, "WindowsTerminal.exe"), (12, 10, "cmd.exe"), (13, 12, "node.exe")])
            .args(13, &["node.exe", "server.js"]);
        assert_eq!(class_of(&f, 10, ""), Class::Other);
    }

    #[test]
    fn plain_shell_in_a_project_is_terminal() {
        let dir = repo("shell");
        let f = Fake::new(&[(10, 1, "WindowsTerminal.exe"), (11, 10, "OpenConsole.exe"), (12, 11, "pwsh.exe")])
            .cwd(12, &dir);
        let Classified { class, project, .. } = classify_with(&f, 10, "", "PowerShell");
        assert_eq!(class, Class::Terminal);
        assert_eq!(project.unwrap().root, dir);
        let f = Fake::new(&[(10, 1, "WindowsTerminal.exe"), (11, 10, "OpenConsole.exe"), (12, 11, "pwsh.exe")]);
        assert_eq!(class_of(&f, 10, "PowerShell"), Class::Other);
    }

    #[test]
    fn conhost_windows_look_at_their_parent_shell() {
        let dir = repo("conhost");
        let f = Fake::new(&[(20, 1, "cmd.exe"), (21, 20, "conhost.exe")]).cwd(20, &dir);
        assert_eq!(class_of(&f, 21, "C:\\Windows\\system32\\cmd.exe"), Class::Terminal);
        let f = Fake::new(&[(20, 1, "cmd.exe"), (21, 20, "conhost.exe"), (22, 20, "claude.exe")]);
        assert_eq!(class_of(&f, 21, "cmd"), Class::AgentTerminal);
    }

    #[test]
    fn console_windows_are_terminals_whichever_process_owns_them() {
        let dir = repo("console");
        let f = Fake::new(&[(20, 1, "cmd.exe"), (21, 20, "conhost.exe")]).cwd(20, &dir);
        for owner in [20, 21] {
            let Classified { class, project, app, .. } = classify_with(&f, owner, CONSOLE_WINDOW, "C:\\Windows\\system32\\cmd.exe");
            assert_eq!(class, Class::Terminal, "{app}");
            assert_eq!(project.unwrap().root, dir);
        }
        assert_eq!(classify_with(&f, 20, "", "").class, Class::Testing, "a bare shell pid is no console window");

        let claude = "C:\\Users\\a\\AppData\\Roaming\\npm\\node_modules\\@anthropic-ai\\claude-code\\cli.js";
        let f = Fake::new(&[(20, 1, "cmd.exe"), (21, 20, "conhost.exe"), (22, 20, "node.exe")])
            .cwd(20, &dir)
            .args(22, &["node.exe", claude]);
        assert_eq!(classify_with(&f, 20, CONSOLE_WINDOW, "cmd").class, Class::AgentTerminal);

        let f = Fake::new(&[(30, 1, "pwsh.exe"), (31, 30, "conhost.exe"), (32, 30, "python.exe")]).cwd(32, &dir);
        assert_eq!(classify_with(&f, 30, CONSOLE_WINDOW, "pwsh").class, Class::Testing);
        let f = Fake::new(&[(40, 1, "claude.exe"), (41, 40, "conhost.exe")]).cwd(40, &dir);
        assert_eq!(classify_with(&f, 40, CONSOLE_WINDOW, "claude").class, Class::AgentTerminal);
        let f = Fake::new(&[(50, 1, "cmd.exe"), (51, 50, "conhost.exe")]);
        assert_eq!(classify_with(&f, 50, CONSOLE_WINDOW, "cmd").class, Class::Other);
    }

    #[test]
    fn a_wsl_prompt_title_names_its_folder() {
        let at = |t: &str| prompt_folder(t).map(|(h, f)| (h.to_string(), f));
        let want = |h: &str, f: &str| Some((h.to_string(), f.to_string()));
        assert_eq!(at("ada@desk: ~/app"), want("desk", "/home/ada/app"));
        assert_eq!(at("ada@desk:~"), want("desk", "/home/ada"));
        assert_eq!(at("root@desk: ~/x"), want("desk", "/root/x"));
        assert_eq!(at("ada@desk: /srv/app"), want("desk", "/srv/app"));
        assert_eq!(at("ada@desk: ~bob/app"), None);
        assert_eq!(at("vim app.rs"), None);
        assert_eq!(at("C:\\Users\\ada"), None);
        assert_eq!(at("Ubuntu-24.04"), None);
        assert_eq!(at("ada on desk: ~/app"), None);
    }

    #[test]
    fn a_wsl_tab_names_its_distro() {
        let d = Distros {
            all: vec![("{0A1B}".into(), "Ubuntu-24.04".into()), ("{FFEE}".into(), "Debian".into())],
            default: Some("{FFEE}".into()),
        };
        let tab = || Fake::new(&[(2, 1, "wsl.exe"), (3, 2, "wslhost.exe")]);
        let shell = |f: Fake, title: &str| wsl_shell(&f, &[(2, 1), (3, 2)], title, &d).map(|(d, h, f)| (d, h.to_string(), f));
        let want = |distro: &str| Some((distro.to_string(), "desk".to_string(), "/home/ada/app".to_string()));
        let title = "ada@desk: ~/app";
        assert_eq!(shell(tab(), title), want("Debian"), "the default distro");
        assert_eq!(shell(tab().args(2, &["wsl.exe", "-d", "ubuntu-24.04", "--cd", "/x"]), title), want("Ubuntu-24.04"));
        assert_eq!(shell(tab().args(2, &["wsl.exe", "--distribution-id", "{0a1b}"]), title), want("Ubuntu-24.04"));
        let both = tab().args(2, &["wsl.exe", "-d", "Debian"]).args(3, &["wslhost.exe", "--distro-id", "{0A1B}", "--vm-id", "{9}"]);
        assert_eq!(shell(both, title), want("Ubuntu-24.04"), "the distro that runs the shell");
        assert_eq!(shell(tab(), "nano notes.txt"), None);
    }

    #[test]
    fn a_wsl_tab_is_classified_from_its_linux_processes() {
        let base = scratch().join(format!("kairos-classify-wsl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let linux_proj = base.join("home").join("ada").join("app");
        let win_proj = base.join("win-other");
        std::fs::create_dir_all(linux_proj.join(".git")).unwrap();
        std::fs::create_dir_all(win_proj.join(".git")).unwrap();

        let map = |p: &str| Some(base.join(p.trim_start_matches('/')));
        let distros = Distros {
            all: vec![("{0A1B}".into(), "Ubuntu-24.04".into())],
            default: Some("{0A1B}".into()),
        };
        let codex_idle = wsl::Shown::parse_with(
            "402\t401\tbash\t/usr/bin/bash\t/home/ada/app\t-bash\n\
             510\t402\tcodex\t/home/ada/.local/bin/codex\t/home/ada/app\tcodex\n",
            map,
        )
        .unwrap();
        let agy = wsl::Shown::parse_with(
            "402\t401\tbash\t/usr/bin/bash\t/home/ada/app\t-bash\n\
             520\t402\tagy\t/home/ada/.local/bin/agy\t/home/ada/app\tagy\n",
            map,
        )
        .unwrap();
        let plain_shell = wsl::Shown::parse_with("402\t401\tbash\t/usr/bin/bash\t/home/ada/app\t-bash\n", map).unwrap();

        let wt = |wt_id: &str| {
            Fake::new(&[(10, 1, "WindowsTerminal.exe"), (11, 10, "wsl.exe"), (12, 11, "wslhost.exe")])
                .cwd(11, &win_proj)
                .cwd(12, &win_proj)
                .args(11, &["wsl.exe", "-d", "Ubuntu-24.04", "-u", "ada"])
                .args(12, &["wslhost.exe", "--distro-id", "{0A1B}", "--vm-id", "{9}"])
                .env(12, "WT_SESSION", wt_id)
                .created_ms(12, 1_700_000_000_000)
                .distros(distros.clone())
        };

        assert_eq!(
            wsl_targets(&wt("tab-1"), &[(11, 1), (12, 2)], &distros),
            [wsl::Target {
                distro: "Ubuntu-24.04".into(),
                user: Some("ada".into()),
                wt_session: Some("tab-1".into()),
                created_ms: Some(1_700_000_000_000),
            }]
        );

        assert!(wsl_targets(&wt("tab-1").elevated(12), &[(11, 1), (12, 2)], &distros).is_empty(), "no guess at an elevated tab's session");

        // Idle Codex (title is only folder basename) and agy (title stays wsl.exe) both count in the Linux project.
        let c = classify_with(&wt("tab-1").wsl("tab-1", codex_idle.clone()), 10, "", "app");
        assert_eq!((c.class, c.project.map(|p| p.root)), (Class::AgentTerminal, Some(linux_proj.clone())));
        let c = classify_with(&wt("tab-2").wsl("tab-2", agy), 10, "", r"C:\Windows\system32\wsl.exe");
        assert_eq!((c.class, c.project.map(|p| p.root)), (Class::AgentTerminal, Some(linux_proj.clone())));

        // Plain shell in the same project is Terminal in that project, not win_proj.
        let c = classify_with(&wt("tab-3").wsl("tab-3", plain_shell), 10, "", "Ubuntu-24.04");
        assert_eq!((c.class, c.project.map(|p| p.root)), (Class::Terminal, Some(linux_proj.clone())));

        // A detached codex app-server daemon left behind is not an interactive agent CLI.
        let daemon = wsl::Shown::parse_with(
            "402\t401\tbash\t/usr/bin/bash\t/home/ada/app\t-bash\n\
             776\t401\tcodex\t/home/ada/.codex/bin/codex\t/home/ada\tcodex\x1fapp-server\x1f--managed-daemon\n",
            map,
        )
        .unwrap();
        let c = classify_with(&wt("tab-d").wsl("tab-d", daemon), 10, "", "Ubuntu-24.04");
        assert_ne!(c.class, Class::AgentTerminal);

        // With several unresolved WSL tabs, fall back to the title rather than dropping titled agents.
        let two_tabs = Fake::new(&[
            (10, 1, "WindowsTerminal.exe"),
            (11, 10, "wsl.exe"),
            (12, 11, "wslhost.exe"),
            (21, 10, "wsl.exe"),
            (22, 21, "wslhost.exe"),
        ])
        .cwd(11, &win_proj)
        .cwd(12, &win_proj)
        .args(12, &["wslhost.exe", "--distro-id", "{0A1B}"])
        .args(22, &["wslhost.exe", "--distro-id", "{0A1B}"])
        .env(12, "WT_SESSION", "tab-1")
        .env(22, "WT_SESSION", "tab-2")
        .distros(distros.clone())
        .wsl("tab-1", codex_idle.clone());
        let c = classify_with(&two_tabs, 10, "", "⠙ working | app");
        assert_eq!((c.class, c.project), (Class::AgentTerminal, None));
        let c = classify_with(&two_tabs, 10, "", "✳ Claude Code");
        assert_eq!((c.class, c.project), (Class::AgentTerminal, None));
        let c = classify_with(&two_tabs, 10, "", "Ubuntu-24.04");
        assert_eq!((c.class, c.project), (Class::Other, None));

        // Titled Claude Code tab while the first probe hasn't answered keeps AgentTerminal with no
        // wrong Windows project, then gains the Linux project once the probe returns.
        let claude_shown = wsl::Shown::parse_with(
            "402\t401\tbash\t/usr/bin/bash\t/home/ada/app\t-bash\n\
             530\t402\tclaude\t/home/ada/.local/bin/claude\t/home/ada/app\tclaude\n",
            map,
        )
        .unwrap();
        let before = classify_with(&wt("claude-tab"), 10, "", "✳ Claude Code");
        assert_eq!((before.class, before.project), (Class::AgentTerminal, None));
        let after = classify_with(&wt("claude-tab").wsl("claude-tab", claude_shown), 10, "", "✳ Claude Code");
        assert_eq!((after.class, after.project.map(|p| p.root)), (Class::AgentTerminal, Some(linux_proj.clone())));

        // When inspection fails, never borrow wsl.exe's stale Windows cwd as the project.
        let c = classify_with(&wt("missing"), 10, "", "Administrator: ⠙ Fix | app");
        assert_eq!((c.class, c.project), (Class::AgentTerminal, None));
        let c = classify_with(&wt("missing"), 10, "", "Ubuntu-24.04");
        assert_eq!((c.class, c.project), (Class::Other, None));

        // wsl --status is a management command in PowerShell, not a WSL shell.
        let mgmt = Fake::new(&[(10, 1, "WindowsTerminal.exe"), (11, 10, "pwsh.exe"), (12, 11, "wsl.exe")])
            .cwd(11, &win_proj)
            .cwd(12, &win_proj)
            .args(12, &["wsl.exe", "--status"])
            .distros(distros);
        let c = classify_with(&mgmt, 10, "", "PowerShell");
        assert_eq!((c.class, c.project.map(|p| p.root)), (Class::Terminal, Some(win_proj)));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_shell_in_kitty_is_a_terminal_next_to_kittys_helpers() {
        let (dir, other) = (repo("kitty-shell"), repo("kitty-started-in"));
        let f = |shell: &'static str| {
            Fake::new(&[(10, 1, "kitty"), (11, 10, "kitten"), (12, 10, shell), (13, 10, "kitten")])
                .args(11, &["/usr/bin/kitten", "__atexit__"])
                .args(13, &["/usr/bin/kitten", "__watch_conf__", "10", "100", "/home/a/.config/kitty/kitty.conf"])
                .cwd(12, &dir)
                .cwd(13, &other)
        };
        let Classified { class, project, .. } = classify_with(&f("fish"), 10, "kitty", "~/kitty-shell");
        assert_eq!((class, project.map(|p| p.root)), (Class::Terminal, Some(dir.clone())));
        let kitten = f("kitten").args(12, &["kitten", "diff", "a", "b"]);
        assert_eq!(classify_with(&kitten, 10, "kitty", "").project.map(|p| p.root), Some(dir.clone()), "one the person runs stays");
    }

    #[cfg(windows)]
    #[test]
    fn a_terminal_window_shows_only_its_own_sessions() {
        let (dir, other) = (repo("handoff"), repo("other-tab"));
        let claude = "C:\\Users\\a\\AppData\\Roaming\\npm\\node_modules\\@anthropic-ai\\claude-code\\cli.js";
        let mut f = Fake::new(&[
            (1, 0, "explorer.exe"),
            (20, 1, "cmd.exe"),
            (21, 20, "conhost.exe"),
            (10, 5, "WindowsTerminal.exe"),
            (11, 10, "OpenConsole.exe"),
            (12, 10, "pwsh.exe"),
            (13, 12, "node.exe"),
        ])
        .cwd(20, &dir)
        .cwd(13, &other)
        .args(13, &["node.exe", claude]);
        assert_eq!(class_of(&f, 10, "cmd"), Class::AgentTerminal, "every tab of every window counts");
        f.tree.show(10, &[20, 10]);
        let Classified { class, project, .. } = classify_with(&f, 10, "", "C:\\Windows\\system32\\cmd.exe");
        assert_eq!((class, project.map(|p| p.root)), (Class::Terminal, Some(dir)), "only the console handed to it");
        assert_eq!(f.tree.parent(20), Some(1));
        f.tree.show(10, &[12]);
        assert_eq!(classify_with(&f, 10, "", "pwsh").project.map(|p| p.root), Some(other), "only its own tab");
        f.tree.show(10, &[12, 20]);
        f.tree.show(21, &[10]);
        let mut all: Vec<u32> = f.tree.descendants(10).into_iter().map(|(c, _)| c).collect();
        all.sort();
        assert_eq!(all, [12, 13, 20, 21], "a cycle lists each process once");
    }

    #[test]
    fn terminal_titles_mark_agents_only_when_the_platform_reads_them() {
        let f = Fake::new(&[(10, 1, "WindowsTerminal.exe"), (12, 10, "pwsh.exe")]);
        for title in ["⠂ Fix the build", "✳ Claude Code", "codex", "opencode - repo", "Claude"] {
            assert_eq!(class_of(&f, 10, title), Class::AgentTerminal, "{title}");
        }
        assert_eq!(class_of(&f, 10, "PowerShell"), Class::Other);
        assert_eq!(class_of(&f, 10, ""), Class::Other);
    }

    #[test]
    fn windows_editors_browsers_and_agent_apps() {
        let f = Fake::new(&[
            (1, 0, "Code.exe"),
            (2, 0, "idea64.exe"),
            (3, 0, "Notepad++.exe"),
            (4, 0, "msedge.exe"),
            (5, 0, "chrome.exe"),
            (6, 0, "Claude.exe"),
            (7, 0, "ChatGPT.exe"),
            (8, 0, "explorer.exe"),
            (9, 0, "godot_v4.3-stable_win64.exe"),
            (10, 0, "Codex.exe"),
            (11, 0, "T3 Code (Beta).exe"),
            (12, 0, "studio64.exe"),
            (13, 0, "Studio One.exe"),
            (14, 0, "rubymine64.exe"),
        ]);
        assert_eq!(class_of(&f, 1, "main.rs - proj - Visual Studio Code"), Class::Editor);
        assert_eq!(class_of(&f, 2, ""), Class::Editor);
        assert_eq!(class_of(&f, 3, ""), Class::Editor);
        assert_eq!(class_of(&f, 9, ""), Class::Editor);
        assert_eq!(class_of(&f, 12, "app \u{2013} MainActivity.kt [app.main]"), Class::Editor, "Android Studio");
        assert_eq!(class_of(&f, 13, ""), Class::Other, "a music app named studio");
        assert_eq!(class_of(&f, 14, ""), Class::Editor, "RubyMine");
        assert_eq!(class_of(&f, 4, "Fix build - Claude Code - Claude"), Class::BrowserUnknown);
        assert_eq!(class_of(&f, 4, "Inbox"), Class::BrowserUnknown);
        assert_eq!(class_of(&f, 5, "Fix build - Claude Code - Claude"), Class::BrowserUnknown);
        assert_eq!(class_of(&f, 5, "Some other tab"), Class::BrowserUnknown);
        assert_eq!(class_of(&f, 6, ""), Class::AgentApp);
        assert_eq!(class_of(&f, 7, ""), Class::AgentApp);
        assert_eq!(class_of(&f, 10, ""), Class::AgentApp);
        assert_eq!(class_of(&f, 11, ""), Class::AgentApp);
        assert_eq!(class_of(&f, 8, ""), Class::Other);
    }

    #[test]
    fn macos_apps_by_executable_or_bundle_id() {
        let dir = repo("macos");
        let f = Fake::new(&[
            (1, 0, "Electron"),
            (2, 0, "Xcode"),
            (3, 0, "safari"),
            (4, 0, "google-chrome"),
            (5, 0, "Claude"),
            (6, 0, "ChatGPT"),
            (7, 0, "Finder"),
            (10, 0, "Terminal"),
            (11, 10, "login"),
            (12, 11, "zsh"),
            (20, 0, "stable"),
            (21, 20, "zsh"),
            (22, 21, "claude"),
        ])
        .cwd(12, &dir);
        let class = |pid, wclass| classify_with(&f, pid, wclass, "").class;
        assert_eq!(class(1, "com.microsoft.VSCode"), Class::Editor);
        assert_eq!(class(1, ""), Class::Other);
        assert_eq!(class(2, "com.apple.dt.Xcode"), Class::Editor);
        assert_eq!(class(3, "com.apple.Safari"), Class::BrowserUnknown);
        assert_eq!(class(4, "com.google.Chrome"), Class::BrowserUnknown);
        assert_eq!(class(5, "com.anthropic.claudefordesktop"), Class::AgentApp);
        assert_eq!(class(6, "com.openai.chat"), Class::AgentApp);
        assert_eq!(class(7, "com.apple.finder"), Class::Other);
        assert_eq!(class(10, "com.apple.Terminal"), Class::Terminal);
        assert_eq!(class(20, "dev.warp.Warp-Stable"), Class::AgentTerminal);
    }

    #[test]
    #[cfg(unix)]
    fn an_unlisted_app_running_a_shell_on_its_own_device_is_a_terminal() {
        let dir = repo("unlisted");
        let f = Fake::new(&[
            (10, 0, "VorssaintDeveloper"),
            (11, 10, "zsh"),
            (12, 11, "claude"),
            (13, 10, "perl"),
            (20, 0, "SomeApp"),
            (21, 20, "zsh"),
            (30, 0, "Code"),
            (31, 30, "zsh"),
            (40, 0, "Notes"),
            (41, 40, "zsh"),
            (50, 0, "Notes"),
            (51, 50, "helper"),
            (52, 51, "zsh"),
        ])
        .tty(11, 1)
        .tty(12, 1)
        .cwd(21, &dir)
        .tty(21, 2)
        .tty(20, 2)
        .tty(31, 3)
        .tty(41, 4)
        .cwd(41, &dir)
        .tty(52, 5)
        .cwd(52, &dir);
        let got = |pid, wclass| {
            let c = classify_with(&f, pid, wclass, "");
            (c.class, c.terminal)
        };
        assert_eq!(got(10, "com.vorssaint.utils.dev"), (Class::AgentTerminal, Terminal::Yes));
        assert_eq!(got(40, "com.apple.Notes"), (Class::Terminal, Terminal::Yes));
        assert_eq!(got(20, ""), (Class::Other, Terminal::No), "started from a terminal, its shell is on the same device");
        assert_eq!(got(30, "com.microsoft.VSCode"), (Class::Editor, Terminal::Never), "an editor's own terminal");
        assert_eq!(got(50, "com.apple.Notes"), (Class::Other, Terminal::No), "a shell under a helper is the helper's");
        let f = Fake { untyped: vec![1], ..f };
        let c = classify_with(&f, 10, "com.vorssaint.utils.dev", "");
        assert_eq!((c.class, c.terminal), (Class::Other, Terminal::Untyped), "its shell didn't take the last keystroke");
    }

    #[test]
    fn a_panel_is_in_front_only_while_its_app_has_the_keys_and_not_its_own_normal_window() {
        let (chrome, iterm, notch) = ((1, 10), (2, 20), (3, 30));
        let typed_in = |app: u32| move |pid: u32| pid == app;
        let now = |normal, panels: &[(u32, u64)], app| PanelFocus::default().front(normal, panels, 0.0, Some(1.0), typed_in(app));
        assert_eq!(now(Some(chrome), &[notch], 3), Some(notch));
        assert_eq!(now(Some(chrome), &[notch], 1), Some(chrome), "typing went to the browser");
        assert_eq!(now(None, &[notch], 3), Some(notch));
        let pinned = (2, 21);
        assert_eq!(now(Some(iterm), &[pinned], 2), Some(iterm), "its own window may have the keys");
        assert_eq!(now(Some(chrome), &[pinned, notch], 3), Some(notch));

        let mut f = PanelFocus::default();
        assert_eq!(f.front(Some(iterm), &[pinned], 10.0, Some(20.0), typed_in(2)), Some(iterm));
        assert_eq!(f.front(Some(chrome), &[pinned], 21.0, Some(20.0), typed_in(2)), Some(chrome), "typed in its normal window, then the browser");
        assert_eq!(f.front(Some(chrome), &[pinned], 30.0, Some(29.5), typed_in(2)), Some(pinned), "typed in the panel over the browser");
        assert_eq!(f.front(Some(chrome), &[pinned], 40.0, Some(29.5), typed_in(2)), Some(pinned), "reading after typing in it");
        assert_eq!(f.front(Some(notch), &[pinned], 41.0, Some(29.5), typed_in(2)), Some(notch), "another app was brought up");
    }

    #[test]
    fn an_editors_folder_is_found_in_a_command_line_joined_into_one() {
        let (from, dir) = (repo("joined-from"), scratch().join(format!("kairos joined app {}", std::process::id())));
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        let line = format!("/usr/share/code/code --no-sandbox {}", dir.display());
        let f = Fake::new(&[(1, 0, "code")]).args(1, &[&line]).cwd(1, &from);
        let title = format!("main.rs - {} - Visual Studio Code", dir.file_name().unwrap().to_string_lossy());
        assert_eq!(classify_with(&f, 1, "Code", &title).project.unwrap().root, dir);
        assert_eq!(classify_with(&f, 1, "Code", "").project.unwrap().root, dir);
        let plain = Fake::new(&[(1, 0, "code")]).args(1, &["/usr/share/code/code"]).cwd(1, &from);
        assert_eq!(classify_with(&plain, 1, "Code", "").project.unwrap().root, from);
    }

    #[test]
    fn trae_and_eclipse_are_editors() {
        for (name, wclass) in [("Trae.exe", ""), ("trae", "Trae"), ("electron", "com.trae.app"), ("eclipse", "Eclipse")] {
            assert_eq!(classify_with(&Fake::new(&[(1, 0, name)]), 1, wclass, "").class, Class::Editor, "{name}");
        }
    }

    #[test]
    fn editor_project_comes_from_the_command_line() {
        let dir = repo("editor");
        let f = Fake::new(&[(1, 0, "Code.exe")]).args(1, &["Code.exe", "--reuse-window", dir.to_str().unwrap()]);
        let Classified { class, project, .. } = classify_with(&f, 1, "", "");
        assert_eq!(class, Class::Editor);
        assert_eq!(project.unwrap().root, dir);
    }

    #[test]
    fn t3_code_with_no_project_in_its_title_takes_none_from_the_agents_it_runs() {
        let (one, two) = (repo("t3-one"), scratch().join(format!("kairos-t3-two-{}", std::process::id())));
        std::fs::create_dir_all(two.join(".git")).unwrap();
        let f = Fake::new(&[(1, 0, "t3code"), (2, 1, "node"), (3, 2, "claude"), (4, 2, "opencode")]).cwd(3, &one).cwd(4, &two);
        for title in ["", "on-a-server / fix the login"] {
            let Classified { class, project, .. } = classify_with(&f, 1, "", title);
            assert_eq!((class, project), (Class::AgentApp, None), "{title:?}");
        }
        let name = two.file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(classify_with(&f, 1, "", &format!("fix the login - {name}")).project.unwrap().root, two);
    }

    #[test]
    fn a_t3_code_title_the_list_does_not_know_is_looked_up_again_at_once() {
        let listed = |thread: &str| t3code::Listed { title: "proj".into(), folder: "/w/proj".into(), threads: Some([thread.to_string()].into()) };
        let list = |ago: u64, title: &str| T3List { at: Instant::now() - Duration::from_secs(ago), title: title.into(), projects: vec![listed("fix it")] };
        assert!(list(1, "T3 Code").holds("proj / fix it"));
        assert!(!list(21, "proj / fix it").holds("proj / fix it"));
        assert!(!list(1, "proj / fix it").holds("proj / Fix the login"), "the thread was renamed");
        assert!(!list(1, "T3 Code").holds("other / fix it"), "a project just added");
        assert!(list(1, "proj / theirs").holds("proj / theirs") && !list(4, "proj / theirs").holds("proj / theirs"));
        assert!(list(4, "T3 Code").holds("T3 Code"));
    }

    #[test]
    fn t3_code_running_an_excluded_projects_agent_is_hidden_only_when_its_title_names_that_project() {
        let (base, hidden, other) = siblings("t3-excluded");
        let ex = excluding(&base, &[hidden.clone()]);
        let f = Fake::new(&[(1, 0, "t3code"), (2, 1, "claude"), (3, 1, "claude")]).cwd(2, &hidden).cwd(3, &other);
        for title in ["", "on-a-server / fix the login"] {
            let c = classify_ex(&f, 1, "", title, &ex);
            assert_eq!((c.class, c.project), (Class::AgentApp, None), "{title:?}");
        }
        let c = classify_ex(&f, 1, "", &format!("fix the login - {}", hidden.file_name().unwrap().to_string_lossy()), &ex);
        assert_eq!((c.class, c.project), (Class::Other, None));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn unknown_app_in_a_project_is_testing() {
        let dir = repo("testing");
        let f = Fake::new(&[(1, 0, "game.exe")]).cwd(1, &dir);
        assert_eq!(class_of(&f, 1, ""), Class::Testing);
    }

    #[test]
    fn an_agent_caught_while_env_starts_it_is_already_the_agent() {
        let dir = repo("env");
        let look = |name: &'static str, args: &[&str]| {
            let f = Fake::new(&[(1, 0, "terminal"), (2, 1, "login"), (3, 2, "zsh"), (4, 3, name)]).cwd(3, &dir).cwd(4, &dir).exe(4, Path::new("/usr/bin/env")).args(4, args);
            let c = classify_with(&f, 1, "com.apple.Terminal", "");
            assert!(c.project.is_some());
            (c.class, c.testing)
        };
        assert_eq!(look("zsh", &["-zsh"]), (Class::Terminal, None), "the shell's copy of itself, before it runs anything");
        assert_eq!(look("env", &["/usr/bin/env", "node", "/opt/homebrew/bin/pi"]), (Class::AgentTerminal, None));
        assert_eq!(look("env", &["/usr/bin/env", "-S", "node", "--no-warnings", "/opt/homebrew/bin/gemini"]), (Class::AgentTerminal, None));
        assert_eq!(look("env", &["/usr/bin/env", "node", "/opt/homebrew/bin/npm"]), (Class::Testing, Some(Testing::Folder)));
        assert_eq!(look("env", &["/usr/bin/env", "python3", "./pi"]), (Class::Testing, Some(Testing::Folder)));
        assert_eq!(look("env", &["env", "PORT=3000", "./server"]), (Class::Testing, Some(Testing::Folder)));
        assert_eq!(look("node", &[]), (Class::Terminal, None), "no command line yet, so it can't be told from an agent");
        assert_eq!(look("bun", &[]), (Class::Terminal, None));
        assert_eq!(look("node", &["node", "/opt/homebrew/bin/codex"]), (Class::AgentTerminal, None));
        assert_eq!(look("node", &["node", "server.js"]), (Class::Testing, Some(Testing::Runtime)));
    }

    #[test]
    fn testing_says_how_the_program_belongs_to_the_project() {
        let dir = repo("tested");
        let elsewhere = dir.parent().unwrap().join("bin");
        let testing = |name: &'static str, exe: &Path| classify_with(&Fake::new(&[(1, 0, name)]).cwd(1, &dir).exe(1, exe), 1, "", "").testing;
        assert_eq!(testing("game.exe", &dir.join("target/debug/game.exe")), Some(Testing::Program));
        assert_eq!(testing("python.exe", &dir.join(".venv/Scripts/python.exe")), Some(Testing::Runtime));
        assert_eq!(testing("node", &elsewhere.join("node")), Some(Testing::Runtime));
        assert_eq!(testing("python3.12", &elsewhere.join("python3.12")), Some(Testing::Runtime));
        assert_eq!(testing("main", &elsewhere.join("go-build1234/b001/exe/main")), Some(Testing::Runtime));
        assert_eq!(testing("notepad.exe", &elsewhere.join("notepad.exe")), Some(Testing::Folder));
        let editor = Fake::new(&[(1, 0, "Code.exe")]).args(1, &["Code.exe", dir.to_str().unwrap()]).cwd(1, &dir);
        assert_eq!(classify_with(&editor, 1, "", "").testing, None);
    }

    #[test]
    fn a_program_from_a_tool_that_installs_as_a_git_clone_is_not_testing() {
        let base = std::env::temp_dir().join(format!("kairos-classify-tool-{}", std::process::id()));
        let nvm = base.join(".nvm");
        std::fs::create_dir_all(nvm.join(".git")).unwrap();
        std::fs::create_dir_all(nvm.join("versions/bin")).unwrap();
        let node = nvm.join("versions/bin/node");

        let f = Fake::new(&[(1, 0, "node")]).cwd(1, &base).exe(1, &node);
        let c = classify_with(&f, 1, "", "");
        assert_eq!((c.class, c.project), (Class::Other, None));

        let term = Fake::new(&[(10, 1, "kitty"), (11, 10, "bash"), (12, 11, "node")]).cwd(11, &base).cwd(12, &base).exe(12, &node);
        let c = classify_with(&term, 10, "", "");
        assert_eq!((c.class, c.project), (Class::Other, None));

        let dir = repo("tool-own");
        let own = Fake::new(&[(1, 0, "node")]).cwd(1, &dir).exe(1, &node);
        assert_eq!(class_of(&own, 1, ""), Class::Testing, "running in a project still counts");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_program_in_a_tool_folder_is_not_testing() {
        let base = std::env::temp_dir().join(format!("kairos-classify-tmp-tool-{}", std::process::id()));
        std::fs::create_dir_all(base.join(".git")).unwrap();
        let f = Fake::new(&[(1, 0, "shadcn")]).cwd(1, &base);
        let c = classify_with(&f, 1, "", "");
        assert_eq!((c.class, c.project), (Class::Other, None));
        let term = Fake::new(&[(10, 1, "kitty"), (11, 10, "bash"), (12, 11, "shadcn")]).cwd(11, &base).cwd(12, &base);
        let c = classify_with(&term, 10, "", "");
        assert_eq!((c.class, c.project), (Class::Other, None));
        let _ = std::fs::remove_dir_all(&base);

        let dir = repo("not-tool");
        let f = Fake::new(&[(1, 0, "game")]).cwd(1, &dir);
        let c = classify_with(&f, 1, "", "");
        assert_eq!((c.class, c.project.map(|p| p.root)), (Class::Testing, Some(dir)));
    }

    fn siblings(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let base = scratch().join(format!("kairos-classify-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        for name in ["a", "ab"] {
            std::fs::create_dir_all(base.join(name).join("secret")).unwrap();
            std::fs::create_dir_all(base.join(name).join(".git")).unwrap();
        }
        let base = base.canonicalize().unwrap();
        (base.clone(), base.join("a"), base.join("ab"))
    }

    fn excluding(base: &Path, folders: &[PathBuf]) -> Exclusions {
        for f in folders {
            kairos_core::exclude::add(base, f).unwrap();
        }
        kairos_core::exclude::load(base).unwrap()
    }

    #[test]
    fn an_antigravity_window_respects_exclusions_when_the_title_cannot_resolve_the_folder() {
        let (base, hidden, other) = siblings("antigravity-excluded");
        let ex = excluding(&base, &[hidden.clone()]);
        let app = Fake::new(&[(10, 1, "antigravity-app")]).cwd(10, &hidden);
        for title in ["", "a long conversation about..."] {
            let c = classify_ex(&app, 10, "", title, &ex);
            assert_eq!((c.class, c.project), (Class::Other, None));
        }
        let app = app.cwd(10, &other);
        let c = classify_ex(&app, 10, "", "chat - a - Antigravity", &ex);
        assert_eq!((c.class, c.project), (Class::Other, None));
        let c = classify_ex(&app, 10, "", "", &ex);
        assert_eq!((c.class, c.project), (Class::AgentApp, None));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn an_editor_window_takes_the_project_its_title_names() {
        let base = std::env::temp_dir().join(format!("kairos-classify-titled-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        for name in ["launched", "shown", "twin/web", "other/web"] {
            std::fs::create_dir_all(base.join(name).join(".git")).unwrap();
        }
        let base = base.canonicalize().unwrap();
        let (launched, shown) = (base.join("launched"), base.join("shown"));
        // One VS Code process started in `launched`, with a terminal and a language server in `shown`.
        let f = Fake::new(&[(10, 1, "code"), (11, 10, "code"), (12, 11, "bash"), (13, 10, "code"), (14, 10, "code")])
            .cwd(10, &launched)
            .cwd(11, &shown)
            .cwd(12, &shown.join(".git"))
            .cwd(13, &base.join("twin/web"))
            .cwd(14, &base.join("other/web"));
        let project = |title: &str, ex: &Exclusions| {
            let c = classify_ex(&f, 10, "", title, ex);
            (c.class, c.project.map(|p| p.root))
        };
        let none = Exclusions::default();
        assert_eq!(project("main.rs - shown - Visual Studio Code", &none), (Class::Editor, Some(shown.clone())));
        assert_eq!(project("\u{25cf} main.rs - launched - Visual Studio Code", &none), (Class::Editor, Some(launched.clone())));
        assert_eq!(project("shown [~/src/shown] \u{2013} main.rs", &none), (Class::Editor, Some(shown.clone())), "a JetBrains title");
        assert_eq!(project("Welcome - Visual Studio Code", &none), (Class::Editor, Some(launched.clone())), "no folder named: where it started");
        assert_eq!(project("main.rs - web - Visual Studio Code", &none), (Class::Editor, Some(launched.clone())), "two folders named web");
        assert_eq!(project("", &none), (Class::Editor, Some(launched.clone())), "no title (macOS)");

        for title in [
            "main.rs - proj [WSL: Ubuntu-24.04] - Visual Studio Code",
            "\u{25cf} main.rs - launched [WSL: Ubuntu-24.04] - Visual Studio Code [Administrator]",
            "main.rs \u{2014} shown [SSH: ada@box] \u{2014} Visual Studio Code",
            "launched [Codespaces: fuzzy adventure] - Visual Studio Code",
            "proj [Dev Container: Node.js] - Visual Studio Code",
        ] {
            assert_eq!(project(title, &none), (Class::Editor, None), "{title}: its folder isn't one here");
        }
        assert_eq!(project("main.rs - shown [Dev Container: Node.js] - Visual Studio Code", &none), (Class::Editor, Some(shown.clone())));
        assert_eq!(project("a [b: c].rs - shown - Visual Studio Code [Administrator]", &none), (Class::Editor, Some(shown.clone())));

        let ex = excluding(&base, &[shown.clone()]);
        assert_eq!(project("main.rs - shown - Visual Studio Code", &ex), (Class::Other, None));
        assert_eq!(project("main.rs - shown [WSL: Ubuntu-24.04] - Visual Studio Code", &ex), (Class::Other, None));
        assert_eq!(project("main.rs - launched - Visual Studio Code", &ex), (Class::Editor, Some(launched.clone())));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn an_editor_opened_from_its_icon_takes_the_folder_its_store_lists() {
        let base = scratch().join(format!("kairos-classify-icon-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        for name in ["shown", "my app", "twin/web", "other/web", "started", "work", "hidden", "a/b/deep"] {
            std::fs::create_dir_all(base.join(name).join(".git")).unwrap();
        }
        let dir = |name: &str| base.join(name);
        let config = |tag: &str, app: &str, uris: &[String], profiles: &[&str]| {
            let config = base.join("config").join(tag);
            vscode::tests::store(&config, app, uris, profiles);
            config
        };
        let uri = |name: &str| vscode::tests::uri(&dir(name));
        let home = dirs::home_dir().unwrap();
        // Nothing the editor runs is in a project.
        let icon = |name: &'static str, config: &Path| Fake::new(&[(10, 1, name), (11, 10, name)]).cwd(10, &home).config(config);
        let project = |f: &Fake, title: &str| classify_with(f, 10, "", title).project.map(|p| p.root);

        let listed = [uri("shown"), uri("my app"), uri("twin/web"), uri("other/web"), uri("work"), uri("gone"), uri("a/b/deep"), "vscode-remote://ssh-remote%2Bbox/home/ada/far".into(), "vscode-remote://ssh-remote%2Bbox/home/ada/deep".into()];
        let code = config("code", "Code", &listed, &["work", "School"]);
        let f = icon("code", &code);
        let c = classify_with(&f, 10, "", "main.rs - shown - Visual Studio Code");
        assert_eq!((c.class, c.project.map(|p| p.root), c.editor), (Class::Editor, Some(dir("shown")), None));
        for (title, name) in [
            ("\u{25cf} main.rs - shown - Visual Studio Code", "shown"),
            ("shown - Visual Studio Code [Administrator]", "shown"),
            ("\u{25cf} shown - Visual Studio Code", "shown"),
            ("main.rs - my app - Visual Studio Code", "my app"),
            ("main.rs - shown - School - Visual Studio Code", "shown"),
        ] {
            assert_eq!(project(&f, title), Some(dir(name)), "{title}");
        }
        for (title, why) in [
            ("main.rs - web - Visual Studio Code", "two folders with that name"),
            ("main.rs - shown (Workspace) - Visual Studio Code", "a workspace of several folders"),
            ("main.rs - gone - Visual Studio Code", "the folder is gone"),
            ("main.rs - far - Visual Studio Code", "on another machine"),
            ("main.rs - deep - Visual Studio Code", "here and on another machine"),
            ("main.rs - shown [SSH: box] - Visual Studio Code", "on another machine"),
            ("notes.md - work - Visual Studio Code", "the profile's name or the folder's"),
            ("shown - notes.md - Visual Studio Code", "a file, with no folder"),
            ("main.rs - unshown - Visual Studio Code", "another folder's name"),
            ("main.rs - Shown - Visual Studio Code", "another folder's name"),
            ("Welcome - Visual Studio Code", "no folder"),
            ("main.rs - shown - Cursor", "another editor's window"),
        ] {
            assert_eq!(project(&f, title), None, "{title}: {why}");
        }

        for (name, app, titled) in [
            ("code-insiders", "Code - Insiders", "Visual Studio Code - Insiders"),
            ("codium", "VSCodium", "VSCodium"),
            ("cursor", "Cursor", "Cursor"),
            ("windsurf", "Windsurf", "Windsurf"),
            ("antigravity-ide", "Antigravity IDE", "Antigravity IDE"),
        ] {
            let f = icon(name, &config(app, app, &[uri("shown")], &[])).cwd(11, &home);
            let wclass = if name == "code-insiders" { "com.microsoft.VSCodeInsiders" } else { "" };
            let c = classify_with(&f, 10, wclass, &format!("main.rs - shown - {titled}"));
            assert_eq!(c.project.map(|p| p.root), Some(dir("shown")), "{app}");
        }

        // Another window of the same editor, started from a terminal in `started`.
        let started = icon("code", &code).cwd(10, &dir("started"));
        assert_eq!(project(&started, "main.rs - shown - Visual Studio Code"), Some(dir("shown")));
        assert_eq!(project(&started, "main.rs - gone - Visual Studio Code"), None);
        assert_eq!(project(&started, "main.rs - started - Visual Studio Code"), Some(dir("started")));

        let own = config("own", "Code", &[uri("shown")], &[]);
        std::fs::write(own.join("Code/User/settings.json"), "{ \"window.title\": \"${activeEditorShort} - ${appName}\" }").unwrap();
        assert_eq!(project(&icon("code", &own), "main.rs - shown - Visual Studio Code"), None, "a title of their own");
        let elsewhere = icon("code", &code).args(10, &["code", "--user-data-dir=/tmp/other"]);
        assert_eq!(project(&elsewhere, "main.rs - shown - Visual Studio Code"), None, "its store is somewhere else");
        std::fs::create_dir_all(base.join("portable/data")).unwrap();
        let portable = icon("code", &code).exe(10, &base.join("portable/code"));
        assert_eq!(project(&portable, "main.rs - shown - Visual Studio Code"), None, "a portable one");

        let ex = excluding(&base.join("config"), &[dir("shown"), dir("other")]);
        for title in ["main.rs - shown - Visual Studio Code", "main.rs - web - Visual Studio Code"] {
            let c = classify_ex(&f, 10, "", title, &ex);
            assert_eq!((c.class, c.project, c.excluded), (Class::Other, None, true), "{title}");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn titles_matter_for_browsers_editors_and_agent_apps_only() {
        assert!(titles_matter("firefox", "") && titles_matter("code", "") && titles_matter("", "jetbrains-idea") && titles_matter("antigravity", ""));
        assert!(titles_matter(&normalize("T3 Code (Beta).exe"), "") && titles_matter(&normalize("T3 Code.exe"), ""));
        assert!(!titles_matter("foot", "foot") && !titles_matter("bash", ""));
    }

    #[test]
    fn an_editor_with_no_project_is_named_from_our_list_and_nothing_else() {
        let (base, a, ab) = siblings("editor-name");
        let ex = excluding(&base, &[a.clone()]);
        let none = Exclusions::default();
        let window = |name: &'static str| Fake::new(&[(10, 1, name)]);
        let got = |f: &Fake, wclass: &str, ex: &Exclusions| {
            let c = classify_ex(f, 10, wclass, "", ex);
            (c.class, c.editor)
        };
        assert_eq!(got(&window("Code.exe"), "", &none), (Class::Editor, Some("code")));
        assert_eq!(got(&window("electron"), "com.microsoft.VSCode", &none), (Class::Editor, Some("com.microsoft.vscode")));
        assert_eq!(got(&window("code-insiders"), "", &none), (Class::Editor, None), "only a whole match");
        assert_eq!(got(&window("secret-ide"), "jetbrains-secret", &none), (Class::Editor, None));

        let in_terminal = |dir: Option<&Path>| {
            let f = Fake::new(&[(10, 1, "WindowsTerminal.exe"), (11, 10, "OpenConsole.exe"), (12, 11, "pwsh.exe"), (13, 12, "nvim.exe")]);
            match dir {
                Some(d) => f.cwd(13, d),
                None => f,
            }
        };
        assert_eq!(got(&in_terminal(None), "", &none), (Class::Editor, Some("nvim")));
        assert_eq!(got(&in_terminal(Some(&ab)), "", &none), (Class::Editor, None), "it has a project");

        let open = window("Code.exe").args(10, &["Code.exe", a.to_str().unwrap()]);
        assert_eq!(got(&open, "", &none), (Class::Editor, None), "it has a project");
        assert_eq!(got(&open, "", &ex), (Class::Other, None), "excluded");
        assert_eq!(got(&in_terminal(Some(&a)), "", &ex), (Class::Other, None), "excluded");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn an_excluded_folder_is_other_with_no_project_whatever_is_in_front() {
        let (base, a, ab) = siblings("excluded");
        let ex = excluding(&base, &[a.clone()]);
        let claude = "C:\\Users\\a\\AppData\\Roaming\\npm\\node_modules\\@anthropic-ai\\claude-code\\cli.js";
        let shell = |dir: &Path| Fake::new(&[(10, 1, "WindowsTerminal.exe"), (11, 10, "OpenConsole.exe"), (12, 11, "pwsh.exe")]).cwd(12, dir);
        let agent = |dir: &Path| {
            Fake::new(&[(10, 1, "WindowsTerminal.exe"), (12, 10, "pwsh.exe"), (13, 12, "node.exe")]).cwd(13, dir).args(13, &["node.exe", claude])
        };
        let editor = |dir: &Path| Fake::new(&[(10, 1, "Code.exe")]).args(10, &["Code.exe", dir.to_str().unwrap()]);
        let game = |dir: &Path| Fake::new(&[(10, 1, "game.exe")]).cwd(10, dir);
        let result = |f: &Fake, ex: &Exclusions| {
            let c = classify_ex(f, 10, "", "", ex);
            (c.class, c.project.map(|p| p.root))
        };
        let none = Exclusions::default();
        let nowhere = (Class::Other, None);

        assert_eq!(result(&shell(&a), &none), (Class::Terminal, Some(a.clone())));
        assert_eq!(result(&shell(&a), &ex), nowhere);
        assert_eq!(result(&shell(&a.join("secret")), &ex), nowhere, "a folder inside it");
        assert_eq!(result(&shell(&ab), &ex), (Class::Terminal, Some(ab.clone())), "a sibling whose name starts the same");
        assert_eq!(result(&agent(&a), &none), (Class::AgentTerminal, Some(a.clone())));
        assert_eq!(result(&agent(&a), &ex), nowhere);
        assert_eq!(result(&agent(&ab), &ex), (Class::AgentTerminal, Some(ab.clone())));
        assert_eq!(result(&editor(&a), &none), (Class::Editor, Some(a.clone())));
        assert_eq!(result(&editor(&a), &ex), nowhere);
        assert_eq!(result(&editor(&ab), &ex), (Class::Editor, Some(ab.clone())));
        assert_eq!(result(&game(&a), &ex), nowhere);
        assert_eq!(result(&game(&ab), &ex), (Class::Testing, Some(ab.clone())));

        let inside = excluding(&base.join("inside"), &[a.join("secret")]);
        assert_eq!(result(&shell(&a.join("secret")), &inside), nowhere, "a folder in a repo");
        assert_eq!(result(&shell(&a), &inside), (Class::Terminal, Some(a.clone())), "the rest of the repo");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn agent_app_windows_say_which_app() {
        let cases = [
            ("claude", "com.anthropic.claudefordesktop", Some(App::ClaudeDesktop)),
            ("claude", "", Some(App::ClaudeDesktop)),
            ("claude-desktop", "Claude", Some(App::ClaudeDesktop)),
            ("chatgpt", "com.openai.codex", Some(App::CodexApp)),
            ("codex", "", Some(App::CodexApp)),
            ("chatgpt", "com.openai.chat", None),
            ("chatgpt", "OpenAI.Codex_2p2nqsd0c76g0", Some(App::CodexApp)),
            ("chatgpt", "OpenAI.ChatGPT-Desktop_2p2nqsd0c76g0", None),
            ("ai.opencode", "ai.opencode.desktop", Some(App::OpencodeDesktop)),
            ("opencode", "", Some(App::OpencodeDesktop)),
            ("t3code", "com.t3tools.t3code", Some(App::T3Code)),
            ("t3-code-(beta)", "", Some(App::T3Code)),
            ("antigravity", "", Some(App::AntigravityApp)),
            ("antigravity-app", "", Some(App::AntigravityApp)),
            ("electron", "com.google.antigravity", Some(App::AntigravityApp)),
            ("antigravity-ide", "", None),
            ("antigravity-cli", "", None),
            ("electron", "com.google.antigravity-ide", None),
            ("amp", "", Some(App::AmpApp)),
            ("amp", "com.ampcode.amp.macos", Some(App::AmpApp)),
            ("amp-desktop", "amp-desktop", Some(App::AmpApp)),
            ("ampere", "", None),
        ];
        for (name, wclass, app) in cases {
            assert_eq!(agent_app(name, wclass), app, "{name} {wclass}");
        }
    }

    #[test]
    fn an_amp_window_takes_no_project_from_the_runner_it_starts() {
        let dir = repo("amp-app");
        let f = Fake::new(&[(1, 0, "amp"), (2, 1, "amp-executor"), (3, 2, "node")]).cwd(3, &dir);
        let Classified { class, project, .. } = classify_with(&f, 1, "Amp", "Fix the login");
        assert_eq!((class, project), (Class::AgentApp, None));
    }

    #[test]
    fn godot_editor_finds_the_open_project_but_skips_manager_game_and_excluded() {
        let base = scratch().join(format!("kairos-classify-godot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let standalone = base.join("game");
        let monorepo = base.join("repo");
        let sub = monorepo.join("client");
        std::fs::create_dir_all(&standalone).unwrap();
        std::fs::write(standalone.join("project.godot"), "config_version=5\n").unwrap();
        std::fs::create_dir_all(monorepo.join(".git")).unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("project.godot"), "config_version=5\n").unwrap();

        let none = Exclusions::default();
        let editor = Fake::new(&[(1, 0, "Godot_v4.5-stable_win64.exe")]).args(1, &["Godot_v4.5-stable_win64.exe", "--path", standalone.to_str().unwrap(), "--editor"]);
        assert_eq!(classify_ex(&editor, 1, "", "My Game - Godot Engine", &none).godot_project, Some(standalone.clone()));

        let nested = Fake::new(&[(1, 0, "godot")]).args(1, &["godot", "--path", sub.to_str().unwrap(), "--editor"]);
        let c = classify_ex(&nested, 1, "Godot", "Client - Godot Engine", &none);
        assert_eq!(c.godot_project, Some(sub.clone()));

        let by_file = Fake::new(&[(1, 0, "godot4")]).args(1, &["godot4", standalone.join("project.godot").to_str().unwrap()]);
        assert_eq!(classify_ex(&by_file, 1, "", "", &none).godot_project, Some(standalone.clone()));

        let by_cwd = Fake::new(&[(1, 0, "godot")]).cwd(1, &standalone).args(1, &["godot", "-e"]);
        assert_eq!(classify_ex(&by_cwd, 1, "", "", &none).godot_project, Some(standalone.clone()));

        let manager = Fake::new(&[(1, 0, "godot")]).cwd(1, &standalone).args(1, &["godot", "--project-manager"]);
        assert_eq!(classify_ex(&manager, 1, "", "Godot Engine - Project Manager", &none).godot_project, None);

        let running_game = Fake::new(&[(1, 0, "godot")]).args(1, &["godot", "--path", standalone.to_str().unwrap(), "--remote-debug", "tcp://127.0.0.1:6007"]);
        assert_eq!(classify_ex(&running_game, 1, "", "My Game (DEBUG)", &none).godot_project, None);

        let ex = excluding(&base.join("ex"), &[monorepo.clone()]);
        assert_eq!(classify_ex(&nested, 1, "Godot", "", &ex).godot_project, None);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn godot_holds_a_project_while_its_editor_or_game_runs() {
        let base = scratch().join(format!("kairos-classify-godot-holds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let game = base.join("game");
        let other = base.join("other");
        for dir in [&game, &other] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("project.godot"), "config_version=5\n").unwrap();
        }
        let g = game.to_str().unwrap();
        let holds = |f: &Fake, dir: &Path| super::godot_holds(f, dir);

        let editor = Fake::new(&[(1, 0, "Godot_v4.5-stable_win64.exe"), (2, 0, "code")])
            .args(1, &["Godot_v4.5-stable_win64.exe", "--path", g, "--editor"])
            .args(2, &["code", g]);
        assert!(holds(&editor, &game));
        assert!(!holds(&editor, &other));

        let by_file = Fake::new(&[(1, 0, "godot4")]).args(1, &["godot4", game.join("project.godot").to_str().unwrap()]);
        assert!(holds(&by_file, &game));
        let by_cwd = Fake::new(&[(1, 0, "godot")]).cwd(1, &game).args(1, &["godot", "-e"]);
        assert!(holds(&by_cwd, &game));
        let running_game = Fake::new(&[(1, 0, "godot")]).args(1, &["godot", "--path", g, "--remote-debug", "tcp://127.0.0.1:6007"]);
        assert!(holds(&running_game, &game));

        let manager = Fake::new(&[(1, 0, "godot")]).cwd(1, &game).args(1, &["godot", "--project-manager"]);
        assert!(!holds(&manager, &game));
        // Godot has moved into the project, so `--path game` from its folder would read game/game.
        let relative = Fake::new(&[(1, 0, "godot")]).cwd(1, &game).args(1, &["godot", "--path", "game", "--editor"]);
        assert!(holds(&relative, &game));
        assert_eq!(classify_ex(&relative, 1, "", "", &Exclusions::default()).godot_project, Some(game.clone()));
        // Found by window class only: `godot_holds` couldn't see it close, so it gets no addon.
        let renamed = Fake::new(&[(1, 0, "myeditor")]).args(1, &["myeditor", "--path", g, "--editor"]);
        assert_eq!(classify_ex(&renamed, 1, "Godot", "", &Exclusions::default()).godot_project, None);
        let unreadable = Fake::new(&[(1, 0, "godot")]);
        assert!(holds(&unreadable, &game) && holds(&unreadable, &other));
        let no_godot = Fake::new(&[(2, 0, "code")]).args(2, &["code", g]);
        assert!(!holds(&no_godot, &game));
        let _ = std::fs::remove_dir_all(&base);
    }
}
