use std::cell::{Cell, OnceCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use kairos_core::event::{App, Class, Testing};
use kairos_core::exclude::Exclusions;
use kairos_core::project::{own_folder, project_from_files, project_of, tool_folder, Project};
use kairos_core::sources::wsl::{distro_root, windows_path};
use kairos_core::sources::{antigravity, opencode, t3code};

use crate::wsl::{self, Distros};

const TERMINALS: &[&str] = &[
    "kitty", "alacritty", "foot", "footclient", "wezterm", "wezterm-gui", "gnome-terminal",
    "gnome-terminal-server", "konsole", "xterm", "urxvt", "st", "tilix", "terminator", "ghostty",
    "xfce4-terminal", "lxterminal", "sakura", "rio", "contour", "com.mitchellh.ghostty",
    "org.wezfurlong.wezterm", "windowsterminal", "openconsole", "conhost", "mintty", "tabby", "hyper",
    "warp", "iterm2", "com.apple.terminal", "com.googlecode.iterm2", "dev.warp.warp", "net.kovidgoyal.kitty",
    "org.alacritty", "com.github.wez.wezterm", "co.zeit.hyper", "ptyxis", "org.gnome.ptyxis", "kgx",
    "org.gnome.console", "cosmic-term", "com.system76.cosmicterm", "mate-terminal", "qterminal", "guake", "yakuake",
];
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
    "goland", "rustrover", "phpstorm", "rider", "datagrip", "godot", "godot4", "idea64", "pycharm64",
    "webstorm64", "rustrover64", "clion64", "goland64", "phpstorm64", "rider64", "datagrip64",
    "notepad++", "devenv", "xcode", "com.apple.dt.xcode", "com.microsoft.vscode", "com.microsoft.vscodeinsiders",
    "com.vscodium", "com.exafunction.windsurf", "com.google.android.studio",
    // An editor with Google's agent in a side panel, like VS Code with an agent extension. On a Mac its program is
    // `Electron`, so only its bundle id names it. The Antigravity app (`antigravity`) stays an agent app.
    "antigravity-ide", "com.google.antigravity-ide",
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

// T3 Code shows every project in one window and starts no process in a project until a thread runs. Its title names the
// open thread's project and its own store says which folder that is.
fn t3_projects() -> Vec<(String, PathBuf)> {
    static READ: Mutex<Option<(Instant, Vec<(String, PathBuf)>)>> = Mutex::new(None);
    let mut read = READ.lock().unwrap_or_else(|e| e.into_inner());
    match &mut *read {
        Some((at, projects)) if at.elapsed() < T3_PROJECTS_FOR => projects.clone(),
        last => {
            // While T3 Code has its store locked, the last list read still holds.
            let projects = t3code::try_projects(&t3code::default_dbs()).or_else(|| last.take().map(|(_, p)| p)).unwrap_or_default();
            *last = Some((Instant::now(), projects.clone()));
            projects
        }
    }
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
    } else {
        None
    }
}

fn is_agent_app(name: &str, wclass: &str) -> bool {
    !is_editor_app(name, wclass) && (is_one_of(AGENT_APPS, name) || is_one_of(AGENT_APPS, wclass) || wclass == "claude")
}

// Classic Windows consoles prepend "Administrator:" when elevated and "Select " while selecting text.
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

/// An editor by its executable or window class alone (a JetBrains IDE started through java needs its command line too).
pub fn is_editor_app(name: &str, wclass: &str) -> bool {
    is_one_of(EDITORS, name) || is_one_of(EDITORS, wclass) || wclass.starts_with("jetbrains-")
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

/// Terminals and editors are classed by the processes they run, which can change while the window stays in front.
pub fn runs_children(name: &str, wclass: &str) -> bool {
    let lower = wclass.to_lowercase();
    wclass == CONSOLE_WINDOW
        || [name, lower.as_str()].iter().any(|n| is_one_of(TERMINALS, n) || is_one_of(EDITORS, n))
        || lower.starts_with("jetbrains-")
}

#[derive(Default)]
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
    /// The terminal device the process runs on, where the system can tell.
    #[cfg(unix)]
    fn tty(&self, _pid: u32) -> Option<u64> {
        None
    }
}

#[derive(Default)]
struct WslArgs {
    distro: Option<String>,
    distro_id: Option<String>,
    user: Option<String>,
    cd: Option<String>,
    cmd: Vec<String>,
}

fn parse_wsl_args(cmdline: &[String]) -> Option<WslArgs> {
    let mut out = WslArgs::default();
    let mut i = 1;
    while i < cmdline.len() {
        let a = cmdline[i].as_str();
        if matches!(a, "--" | "-e" | "--exec") {
            out.cmd = cmdline[i + 1..].to_vec();
            return Some(out);
        }
        if !a.starts_with('-') {
            out.cmd = cmdline[i..].to_vec();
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
            "-d" | "--distribution" => out.distro = next(&mut i),
            "--distribution-id" => out.distro_id = next(&mut i),
            "-u" | "--user" => out.user = next(&mut i),
            "--cd" => out.cd = next(&mut i),
            "--shell-type" => {
                let _ = next(&mut i);
            }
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

fn unwrap_env(mut cmd: &[String]) -> &[String] {
    while let Some(first) = cmd.first() {
        let base = first.rsplit(['/', '\\']).next().unwrap_or(first);
        if !base.eq_ignore_ascii_case("env") {
            break;
        }
        cmd = &cmd[1..];
        let mut opts = true;
        while let Some(arg) = cmd.first() {
            if opts && arg == "--" {
                opts = false;
                cmd = &cmd[1..];
                continue;
            }
            if opts && arg.starts_with('-') {
                let takes_val = matches!(
                    arg.as_str(),
                    "-u" | "--unset" | "-C" | "--chdir" | "-S" | "--split-string" | "--block-signal" | "--default-signal" | "--ignore-signal"
                );
                cmd = if takes_val && cmd.len() >= 2 { &cmd[2..] } else { &cmd[1..] };
                continue;
            }
            if let Some((k, _)) = arg.split_once('=') {
                if !k.is_empty() && !k.contains('/') {
                    opts = false;
                    cmd = &cmd[1..];
                    continue;
                }
            }
            break;
        }
    }
    cmd
}

fn is_agent_command(name: &str, comm: &str, args: &[String], check_fx: bool) -> bool {
    if name.starts_with("python") || name == "hermes" || comm == "hermes" {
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
    if (name == "amp" || comm == "amp") && args.iter().take(3).any(|a| a.ends_with("plugin-runtime.ts")) {
        return false;
    }
    // OpenCode 2 starts its background server as its own child, running in the home folder.
    if (name == "opencode" || comm == "opencode") && args.iter().skip(1).take(3).any(|a| a == "--service") {
        return false;
    }
    // A JSON viewer is called fx too; Vercel's fx has a folder of its own.
    if name == "fx" || comm == "fx" {
        return check_fx && kairos_core::sources::fx::home().is_some_and(|h| h.is_dir());
    }
    if AGENT_CLIS.contains(&comm) || AGENT_CLIS.contains(&name) {
        return true;
    }
    matches!(name, "node" | "bun")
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

fn is_agent_cli<P: Procs>(p: &P, pid: u32) -> bool {
    let (name, comm) = (p.name(pid), p.comm(pid));
    if name == "wsl" {
        return parse_wsl_args(&p.cmdline(pid)).is_some_and(|w| {
            let cmd = unwrap_env(&w.cmd);
            let Some(prog) = cmd.first() else { return false };
            let base = normalize(prog.rsplit(['/', '\\']).next().unwrap_or(prog));
            is_agent_command(&base, &base, cmd, false)
        });
    }
    let needs_args = name.starts_with("python")
        || matches!(name.as_str(), "hermes" | "amp" | "opencode" | "node" | "bun")
        || matches!(comm.as_str(), "hermes" | "amp" | "opencode");
    let args = if needs_args { p.cmdline(pid) } else { Vec::new() };
    is_agent_command(&name, &comm, &args, true)
}

/// Looks projects up for one classification. Meeting an excluded folder leaves no project behind
/// and makes the whole window `other`, the way a private browser window is recorded.
struct Guard<'a> {
    ex: &'a Exclusions,
    hit: Cell<bool>,
    tested: Cell<Option<Testing>>,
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

fn editor_project<P: Procs>(p: &P, pid: u32, g: &Guard) -> Option<Project> {
    let base = p.cwd(pid);
    for arg in p.cmdline(pid).iter().skip(1).filter(|a| !a.starts_with('-')) {
        let path = match &base {
            Some(b) => b.join(arg),
            None => PathBuf::from(arg),
        };
        if path.exists() {
            if let Some(proj) = g.project(&path) {
                return Some(proj);
            }
        }
    }
    base.as_deref()
        .and_then(|b| g.project(b))
        .or_else(|| p.tree().descendants(pid).into_iter().find_map(|(d, _)| p.cwd(d).and_then(|c| g.project(&c))))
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
    let args = p
        .cmdline(pid)
        .into_iter()
        .skip(1)
        .filter(|a| !a.starts_with('-'))
        .map(|a| match &base {
            Some(b) => b.join(a),
            None => PathBuf::from(a),
        })
        .filter(|d| d.exists());
    let dirs = args.chain(base.clone()).chain(p.tree().descendants(pid).into_iter().filter_map(|(d, _)| p.cwd(d)));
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

struct WslEnv<'a> {
    distros: OnceCell<Distros>,
    load_distros: &'a dyn Fn() -> Distros,
    root: &'a dyn Fn(&str) -> PathBuf,
    own_host: &'a dyn Fn(&Path, &str) -> bool,
    map_path: &'a dyn Fn(&Path, &str) -> Option<PathBuf>,
}

impl WslEnv<'_> {
    fn distros(&self) -> &Distros {
        self.distros.get_or_init(self.load_distros)
    }
}

impl WslEnv<'static> {
    fn live() -> WslEnv<'static> {
        WslEnv {
            distros: OnceCell::new(),
            load_distros: &wsl::installed,
            root: &distro_root,
            own_host: &wsl::own_host,
            map_path: &windows_path,
        }
    }
}

fn wsl_distro<P: Procs>(p: &P, desc: &[(u32, usize)], for_wsl: Option<u32>, distros: &Distros) -> Option<String> {
    let host_arg = |pid: u32| {
        let args = p.cmdline(pid);
        let id = args.windows(2).find(|w| w[0] == "--distro-id").map(|w| w[1].as_str())?;
        distros.by_id(id)
    };
    let wsl_arg = |pid: u32| {
        let args = parse_wsl_args(&p.cmdline(pid))?;
        args.distro
            .as_deref()
            .and_then(|n| distros.by_name(n))
            .or_else(|| args.distro_id.as_deref().and_then(|id| distros.by_id(id)))
    };
    if let Some(w) = for_wsl {
        if let Some(d) = p
            .tree()
            .descendants(w)
            .into_iter()
            .filter(|&(c, _)| p.name(c) == "wslhost")
            .find_map(|(c, _)| host_arg(c))
            .or_else(|| wsl_arg(w))
        {
            return Some(d.to_string());
        }
    }
    desc.iter()
        .filter(|&&(c, _)| p.name(c) == "wslhost")
        .find_map(|&(c, _)| host_arg(c))
        .or_else(|| desc.iter().filter(|&&(c, _)| p.name(c) == "wsl").find_map(|&(c, _)| wsl_arg(c)))
        .or_else(|| distros.default_name())
        .map(String::from)
}

/// The distro, host and Linux folder of a WSL shell in this terminal. Kairos can't see the processes inside WSL, so the
/// folder comes from the title the shell sets.
fn wsl_shell<'a, P: Procs>(p: &P, desc: &[(u32, usize)], title: &'a str, distros: &Distros) -> Option<(String, &'a str, String)> {
    let distro = wsl_distro(p, desc, None, distros)?;
    let (host, folder) = prompt_folder(title)?;
    Some((distro, host, folder))
}

fn wsl_folder_with<P: Procs>(p: &P, desc: &[(u32, usize)], title: &str, env: &WslEnv) -> Option<PathBuf> {
    let (distro, host, folder) = wsl_shell(p, desc, title, env.distros())?;
    let root = (env.root)(&distro);
    (env.own_host)(&root, host).then(|| (env.map_path)(&root, &folder)).flatten()
}

enum WslCd {
    Dir(PathBuf),
    Other,
    Inherited,
}

fn wsl_cd<P: Procs>(p: &P, desc: &[(u32, usize)], wsl: u32, env: &WslEnv) -> WslCd {
    let Some(args) = parse_wsl_args(&p.cmdline(wsl)) else {
        return WslCd::Other;
    };
    let Some(dir) = args.cd else {
        return WslCd::Inherited;
    };
    let map_linux = |linux: &str| {
        let distro = wsl_distro(p, desc, Some(wsl), env.distros())?;
        let root = (env.root)(&distro);
        (env.map_path)(&root, linux)
    };
    if dir.starts_with('/') {
        return map_linux(&dir).map_or(WslCd::Other, WslCd::Dir);
    }
    if dir == "~" {
        return WslCd::Other;
    }
    if let Some(rest) = dir.strip_prefix("~/") {
        let Some(user) = args.user else {
            return WslCd::Other;
        };
        let home = if user == "root" { "/root".to_string() } else { format!("/home/{user}") };
        return map_linux(&format!("{home}/{rest}")).map_or(WslCd::Other, WslCd::Dir);
    }
    let path = PathBuf::from(&dir);
    if path.is_absolute() {
        WslCd::Dir(path)
    } else {
        p.cwd(wsl).map_or(WslCd::Other, |c| WslCd::Dir(c.join(path)))
    }
}

fn check_wsl_dir(dir: &Path, g: &Guard) -> Option<Project> {
    if g.ex.covers(dir) {
        g.hit.set(true);
        return None;
    }
    dir.is_dir().then(|| g.project(dir)).flatten()
}

fn wsl_agent_project<P: Procs>(p: &P, desc: &[(u32, usize)], wsl: u32, g: &Guard, env: &WslEnv) -> Option<Project> {
    match wsl_cd(p, desc, wsl, env) {
        WslCd::Dir(dir) => check_wsl_dir(&dir, g),
        WslCd::Other => None,
        WslCd::Inherited => p.cwd(wsl).and_then(|c| g.project(&c)),
    }
}

fn deepest_wsl<P: Procs>(p: &P, desc: &[(u32, usize)]) -> Option<u32> {
    let mut wsls: Vec<(u32, usize)> = desc
        .iter()
        .copied()
        .filter(|&(c, _)| p.name(c) == "wsl" && !is_wsl_management(p, c))
        .collect();
    wsls.sort_by_key(|&(c, d)| std::cmp::Reverse((d, c)));
    wsls.iter()
        .find(|&&(c, _)| parse_wsl_args(&p.cmdline(c)).is_some_and(|a| a.cd.is_some()))
        .or_else(|| wsls.first())
        .map(|&(c, _)| c)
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

fn classify_terminal<P: Procs>(p: &P, pid: u32, console: bool, title: &str, g: &Guard, env: &WslEnv) -> (Class, Option<Project>) {
    let titled_agent = P::TITLE_HINTS && is_agent_title(title);
    let mut desc = terminal_tree(p, pid, console);
    desc.retain(|(c, _)| !is_console_host(&p.name(*c)));
    let agent = desc.iter().filter(|(c, _)| is_agent_cli(p, *c)).max_by_key(|(c, d)| (*d, *c));
    if let Some(&(a, _)) = agent {
        let a = started_agent(p, &desc, a);
        let project = if p.name(a) == "wsl" {
            wsl_agent_project(p, &desc, a, g, env)
        } else {
            p.cwd(a)
                .and_then(|c| g.project(&c))
                .or_else(|| moved_tui_folder(p, a, opencode_tui_folder).and_then(|f| g.project(&f)))
        };
        return (Class::AgentTerminal, project);
    }
    // `wslhost` is WSL's own host helper, not a program the person is running or testing.
    let deepest = desc
        .iter()
        .filter(|&&(c, _)| p.name(c) != "wslhost" && !is_wsl_management(p, c))
        .max_by_key(|(c, d)| (*d, *c))
        .map(|&(c, _)| c);
    let has_wsl = desc.iter().any(|&(c, _)| p.name(c) == "wslhost" || (p.name(c) == "wsl" && !is_wsl_management(p, c)));
    if titled_agent {
        let project = if has_wsl {
            wsl_folder_with(p, &desc, title, env)
                .and_then(|f| check_wsl_dir(&f, g))
                .or_else(|| {
                    if g.hit.get() {
                        return None;
                    }
                    match deepest_wsl(p, &desc).map(|w| (w, wsl_cd(p, &desc, w, env))) {
                        Some((_, WslCd::Dir(dir))) => check_wsl_dir(&dir, g),
                        Some((w, WslCd::Other)) => deepest.filter(|&d| d != w).and_then(|d| p.cwd(d)).and_then(|c| g.project(&c)),
                        _ => deepest.and_then(|d| p.cwd(d)).and_then(|c| g.project(&c)),
                    }
                })
        } else {
            deepest.and_then(|d| p.cwd(d)).and_then(|c| g.project(&c))
        };
        return (Class::AgentTerminal, project);
    }
    if has_wsl {
        if prompt_folder(title).is_some() {
            return match wsl_folder_with(p, &desc, title, env).and_then(|f| check_wsl_dir(&f, g)) {
                Some(proj) => (Class::Terminal, Some(proj)),
                None => (Class::Other, None),
            };
        }
        if let Some(w) = deepest_wsl(p, &desc) {
            match wsl_cd(p, &desc, w, env) {
                WslCd::Dir(dir) => {
                    if let Some(proj) = check_wsl_dir(&dir, g) {
                        return (Class::Terminal, Some(proj));
                    }
                    if g.hit.get() || deepest == Some(w) {
                        return (Class::Other, None);
                    }
                }
                WslCd::Other => {
                    if deepest == Some(w) {
                        return (Class::Other, None);
                    }
                }
                WslCd::Inherited => {}
            }
        }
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
        return (Class::Editor, editor_project(p, deep, g));
    }
    match process_project(p, deep, g) {
        Some(proj) => (Class::Testing, Some(proj)),
        None => (Class::Other, None),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Classified {
    pub class: Class,
    pub project: Option<Project>,
    pub app: String,
    pub testing: Option<Testing>,
}

pub fn classify_with<P: Procs>(p: &P, pid: u32, wclass: &str, title: &str, ex: &Exclusions) -> Classified {
    classify_with_env(p, pid, wclass, title, ex, &WslEnv::live())
}

fn classify_with_env<P: Procs>(p: &P, pid: u32, wclass: &str, title: &str, ex: &Exclusions, env: &WslEnv) -> Classified {
    let app = p.name(pid);
    let g = Guard { ex, hit: Cell::new(false), tested: Cell::new(None) };
    let (class, project) = classify_parts(p, pid, &app, wclass, title, &g, env);
    if g.hit.get() {
        return Classified { class: Class::Other, project: None, app, testing: None };
    }
    let testing = if class == Class::Testing { g.tested.get() } else { None };
    Classified { class, project, app, testing }
}

fn classify_parts<P: Procs>(p: &P, pid: u32, name: &str, wclass: &str, title: &str, g: &Guard, env: &WslEnv) -> (Class, Option<Project>) {
    let console = wclass == CONSOLE_WINDOW;
    let wclass = wclass.to_lowercase();
    if console || is_terminal(name, &wclass) {
        return classify_terminal(p, pid, console, title, g, env);
    }
    if is_browser(name, &wclass) {
        return (Class::BrowserUnknown, None);
    }
    if is_agent_app(name, &wclass) || name == "claude" {
        if is_one_of(T3_CODE, name) || is_one_of(T3_CODE, &wclass) {
            if let Some(folder) = t3code::titled_folder(title, &t3_projects()) {
                return (Class::AgentApp, g.project(folder));
            }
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
        return (Class::AgentApp, titled_project(p, pid, title, g).or_else(|| editor_project(p, pid, g)));
    }
    if is_editor(p, name, &wclass, pid) {
        return (Class::Editor, titled_project(p, pid, title, g).or_else(|| editor_project(p, pid, g)));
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
    }

    impl Fake {
        fn new(list: &[(u32, u32, &'static str)]) -> Fake {
            let mut f = Fake { tree: Tree::default(), procs: HashMap::new(), exes: HashMap::new() };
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
    }

    fn classify_with<P: Procs>(p: &P, pid: u32, wclass: &str, title: &str) -> Classified {
        super::classify_with(p, pid, wclass, title, &Exclusions::default())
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
        assert!(is_agent_title("Administrator: ⠙ Fix the parser | proj") && is_agent_title("Select Administrator: ✳ Claude Code"));
        assert!(!is_agent_title("pip install requests") && !is_agent_title("api-server: bash") && !is_agent_title("pi@raspberrypi: ~"));
        assert!(!is_agent_title("xampp control panel") && !is_agent_title("vim example.py"));
        assert!(!is_agent_title("Administrator: PowerShell") && !is_agent_title("Select proj"));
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
        assert_eq!(at("Administrator: ada@desk: ~/app"), want("desk", "/home/ada/app"));
        assert_eq!(at("Select ada@desk: ~/app"), want("desk", "/home/ada/app"));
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
    fn wsl_agent_command_classifies_the_terminal_and_uses_cd_for_the_project() {
        let base = std::env::temp_dir().join(format!("kairos-classify-wsl-agent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let wsl_root = base.join("wsl-ubuntu");
        let wsl_proj = wsl_root.join("root/kairos-lab/proj");
        let wsl_plain = wsl_root.join("root/plain");
        let win_repo = base.join("win-repo");
        let work = base.join("work");
        let kd = work.join("kd");
        for d in [wsl_proj.join(".git"), wsl_plain.clone(), win_repo.join(".git"), kd.clone()] {
            std::fs::create_dir_all(d).unwrap();
        }
        let distros = || Distros {
            all: vec![("{0A1B}".into(), "Ubuntu-24.04".into())],
            default: Some("{0A1B}".into()),
        };
        let root_fn = |_: &str| wsl_root.clone();
        let own_host = |_: &Path, h: &str| h.eq_ignore_ascii_case("desk");
        let map_path = |root: &Path, linux: &str| linux.strip_prefix('/').map(|r| root.join(r));
        let env = WslEnv { distros: OnceCell::new(), load_distros: &distros, root: &root_fn, own_host: &own_host, map_path: &map_path };
        let none = Exclusions::default();

        // Mirrors the real lab process tree on Windows, including wslhost with a higher PID than powershell.
        let lab = Fake::new(&[
            (10, 1, "WindowsTerminal.exe"),
            (11, 10, "hosted-compute-agent"),
            (12, 11, "bash.exe"),
            (13, 12, "lab.exe"),
            (14, 13, "kairosd.exe"),
            (15, 13, "wsl.exe"),
            (16, 15, "wsl.exe"),
            (5352, 16, "wslhost.exe"),
            (212, 16, "powershell.exe"),
            (5353, 5352, "conhost.exe"),
        ])
        .cwd(13, &win_repo)
        .cwd(14, &kd)
        .cwd(15, &work)
        .cwd(16, &work)
        .cwd(5352, &work)
        .cwd(212, &wsl_proj)
        .args(15, &[
            "C:\\Windows\\system32\\wsl.exe", "-d", "Ubuntu-24.04", "--cd", "/root/kairos-lab/proj", "--",
            "env", "HOME=/root", "TERM=xterm-256color", "/root/.kairos-lab/codex-0.179.0/bin/codex", "--no-alt-screen",
        ])
        .args(16, &[
            "C:\\Windows\\system32\\wsl.exe", "-d", "Ubuntu-24.04", "--cd", "/root/kairos-lab/proj", "--",
            "env", "HOME=/root", "TERM=xterm-256color", "/root/.kairos-lab/codex-0.179.0/bin/codex", "--no-alt-screen",
        ])
        .args(5352, &["--distro-id", "{0A1B}", "--handle", "816"]);

        for title in ["C:\\ProgramData\\GitHub\\HostedComputeAgent\\hosted-compute-agent", "proj", "⠙ Fix bug | proj"] {
            let c = classify_with_env(&lab, 10, "", title, &none, &env);
            assert_eq!(c.class, Class::AgentTerminal, "{title}");
            assert_eq!(c.project.as_ref().map(|p| p.root.as_path()), Some(wsl_proj.as_path()), "{title}");
        }

        // An explicit `--cd` to a non-project never falls back to wsl.exe's Windows launch folder.
        let plain = Fake::new(&[(10, 1, "WindowsTerminal.exe"), (11, 10, "wsl.exe"), (12, 11, "wslhost.exe")])
            .cwd(11, &win_repo)
            .cwd(12, &win_repo)
            .args(11, &["wsl.exe", "-d", "Ubuntu-24.04", "--cd", "/root/plain", "--", "codex"])
            .args(12, &["--distro-id", "{0A1B}"]);
        let c = classify_with_env(&plain, 10, "", "", &none, &env);
        assert_eq!((c.class, c.project), (Class::AgentTerminal, None));

        // Without `--cd`, WSL inherits wsl.exe's Windows folder.
        let inherited = Fake::new(&[(10, 1, "WindowsTerminal.exe"), (11, 10, "wsl.exe"), (12, 11, "wslhost.exe")])
            .cwd(11, &win_repo)
            .cwd(12, &win_repo)
            .args(11, &["wsl.exe", "-d", "Ubuntu-24.04", "--", "claude"])
            .args(12, &["--distro-id", "{0A1B}"]);
        let c = classify_with_env(&inherited, 10, "", "", &none, &env);
        assert_eq!((c.class, c.project.map(|p| p.root)), (Class::AgentTerminal, Some(win_repo.clone())));

        // Service/management invocations are not agent terminals.
        let service = Fake::new(&[(10, 1, "WindowsTerminal.exe"), (11, 10, "wsl.exe")])
            .args(11, &["wsl.exe", "-d", "Ubuntu-24.04", "--", "opencode", "serve", "--service"]);
        assert_ne!(classify_with_env(&service, 10, "", "", &none, &env).class, Class::AgentTerminal);
        let list = Fake::new(&[(10, 1, "WindowsTerminal.exe"), (11, 10, "wsl.exe")])
            .args(11, &["wsl.exe", "--list", "--running", "--quiet"]);
        assert_eq!(classify_with_env(&list, 10, "", "", &none, &env).class, Class::Other);

        // Exclusions apply to the resolved WSL folder.
        let ex = excluding(&base.join("ex"), &[wsl_proj.clone()]);
        let c = classify_with_env(&lab, 10, "", "⠙ Fix bug | proj", &ex, &env);
        assert_eq!((c.class, c.project), (Class::Other, None));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn wsl_interactive_terminal_ignores_wslhost_and_uses_cd_and_titles() {
        let base = std::env::temp_dir().join(format!("kairos-classify-wsl-term-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let wsl_root = base.join("wsl-ubuntu");
        let wsl_proj = wsl_root.join("home/ada/proj");
        let wsl_other = wsl_root.join("home/ada/other");
        let win_repo = repo("wsl-win-repo");
        for d in [wsl_proj.join(".git"), wsl_other.join(".git")] {
            std::fs::create_dir_all(d).unwrap();
        }
        let distros = || Distros {
            all: vec![("{0A1B}".into(), "Ubuntu-24.04".into())],
            default: Some("{0A1B}".into()),
        };
        let root_fn = |_: &str| wsl_root.clone();
        let own_host = |_: &Path, h: &str| h.eq_ignore_ascii_case("desk");
        let map_path = |root: &Path, linux: &str| linux.strip_prefix('/').map(|r| root.join(r));
        let env = WslEnv { distros: OnceCell::new(), load_distros: &distros, root: &root_fn, own_host: &own_host, map_path: &map_path };
        let none = Exclusions::default();

        // Interactive WSL started with `--cd` from a different Windows repo, with a nested wslhost.
        let f = Fake::new(&[
            (10, 1, "WindowsTerminal.exe"),
            (11, 10, "wsl.exe"),
            (12, 11, "wsl.exe"),
            (13, 12, "wslhost.exe"),
            (14, 13, "conhost.exe"),
            (15, 10, "kairosd.exe"),
            (16, 15, "wsl.exe"),
        ])
        .cwd(11, &win_repo)
        .cwd(12, &win_repo)
        .cwd(13, &win_repo)
        .args(11, &["wsl.exe", "-d", "Ubuntu-24.04", "--cd", "/home/ada/proj"])
        .args(12, &["wsl.exe", "-d", "Ubuntu-24.04", "--cd", "/home/ada/proj"])
        .args(13, &["--distro-id", "{0A1B}"])
        .args(16, &["wsl.exe", "--list", "--running", "--quiet"]);

        let run = |title: &str, ex: &Exclusions| {
            let c = classify_with_env(&f, 10, "", title, ex, &env);
            (c.class, c.project.map(|p| p.root))
        };
        assert_eq!(run("⠙ Fix bug | proj", &none), (Class::AgentTerminal, Some(wsl_proj.clone())));
        assert_eq!(run("Administrator: ⠙ Fix bug | proj", &none), (Class::AgentTerminal, Some(wsl_proj.clone())));
        assert_eq!(run("proj", &none), (Class::Terminal, Some(wsl_proj.clone())));
        assert_eq!(run("please write hello | proj", &none), (Class::Terminal, Some(wsl_proj.clone())));
        assert_eq!(run("ada@desk: ~/other", &none), (Class::Terminal, Some(wsl_other.clone())));
        assert_eq!(run("ada@desk: ~", &none), (Class::Other, None));
        assert_eq!(run("ada@remote: ~/proj", &none), (Class::Other, None));

        let ex = excluding(&base.join("ex"), &[wsl_proj.clone()]);
        assert_eq!(run("⠙ Fix bug | proj", &ex), (Class::Other, None));
        assert_eq!(run("proj", &ex), (Class::Other, None));

        // Without `--cd`, wslhost must not turn the WSL terminal into Testing in the Windows folder.
        let no_cd = Fake::new(&[(10, 1, "WindowsTerminal.exe"), (11, 10, "wsl.exe"), (12, 11, "wslhost.exe")])
            .cwd(11, &win_repo)
            .cwd(12, &win_repo)
            .args(11, &["wsl.exe", "-d", "Ubuntu-24.04"])
            .args(12, &["--distro-id", "{0A1B}"]);
        let c = classify_with_env(&no_cd, 10, "", "Ubuntu-24.04", &none, &env);
        assert_eq!((c.class, c.project.map(|p| p.root)), (Class::Terminal, Some(win_repo.clone())));
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(win_repo.parent().unwrap());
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
        ]);
        assert_eq!(class_of(&f, 1, "main.rs - proj - Visual Studio Code"), Class::Editor);
        assert_eq!(class_of(&f, 2, ""), Class::Editor);
        assert_eq!(class_of(&f, 3, ""), Class::Editor);
        assert_eq!(class_of(&f, 9, ""), Class::Editor);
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
    fn editor_project_comes_from_the_command_line() {
        let dir = repo("editor");
        let f = Fake::new(&[(1, 0, "Code.exe")]).args(1, &["Code.exe", "--reuse-window", dir.to_str().unwrap()]);
        let Classified { class, project, .. } = classify_with(&f, 1, "", "");
        assert_eq!(class, Class::Editor);
        assert_eq!(project.unwrap().root, dir);
    }

    #[test]
    fn unknown_app_in_a_project_is_testing() {
        let dir = repo("testing");
        let f = Fake::new(&[(1, 0, "game.exe")]).cwd(1, &dir);
        assert_eq!(class_of(&f, 1, ""), Class::Testing);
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
            let c = super::classify_with(&app, 10, "", title, &ex);
            assert_eq!((c.class, c.project), (Class::Other, None));
        }
        let app = app.cwd(10, &other);
        let c = super::classify_with(&app, 10, "", "chat - a - Antigravity", &ex);
        assert_eq!((c.class, c.project), (Class::Other, None));
        let c = super::classify_with(&app, 10, "", "", &ex);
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
            let c = super::classify_with(&f, 10, "", title, ex);
            (c.class, c.project.map(|p| p.root))
        };
        let none = Exclusions::default();
        assert_eq!(project("main.rs - shown - Visual Studio Code", &none), (Class::Editor, Some(shown.clone())));
        assert_eq!(project("\u{25cf} main.rs - launched - Visual Studio Code", &none), (Class::Editor, Some(launched.clone())));
        assert_eq!(project("shown [~/src/shown] \u{2013} main.rs", &none), (Class::Editor, Some(shown.clone())), "a JetBrains title");
        assert_eq!(project("Welcome - Visual Studio Code", &none), (Class::Editor, Some(launched.clone())), "no folder named: where it started");
        assert_eq!(project("main.rs - web - Visual Studio Code", &none), (Class::Editor, Some(launched.clone())), "two folders named web");
        assert_eq!(project("", &none), (Class::Editor, Some(launched.clone())), "no title (macOS)");

        let ex = excluding(&base, &[shown.clone()]);
        assert_eq!(project("main.rs - shown - Visual Studio Code", &ex), (Class::Other, None));
        assert_eq!(project("main.rs - launched - Visual Studio Code", &ex), (Class::Editor, Some(launched.clone())));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn titles_matter_for_browsers_editors_and_agent_apps_only() {
        assert!(titles_matter("firefox", "") && titles_matter("code", "") && titles_matter("", "jetbrains-idea") && titles_matter("antigravity", ""));
        assert!(titles_matter(&normalize("T3 Code (Beta).exe"), "") && titles_matter(&normalize("T3 Code.exe"), ""));
        assert!(!titles_matter("foot", "foot") && !titles_matter("bash", ""));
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
            let c = super::classify_with(f, 10, "", "", ex);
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
            ("t3code", "com.t3tools.t3code", None),
            ("antigravity", "", Some(App::AntigravityApp)),
            ("antigravity-app", "", Some(App::AntigravityApp)),
            ("electron", "com.google.antigravity", Some(App::AntigravityApp)),
            ("antigravity-ide", "", None),
            ("antigravity-cli", "", None),
            ("electron", "com.google.antigravity-ide", None),
        ];
        for (name, wclass, app) in cases {
            assert_eq!(agent_app(name, wclass), app, "{name} {wclass}");
        }
    }
}
