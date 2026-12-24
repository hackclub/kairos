use std::env::consts::{ARCH, OS};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use crate::term::{DOWN, ENTER, ESC};

/// When every text is on screen, press the keys.
pub type Rule = (&'static [&'static str], &'static [&'static str]);

#[derive(Default)]
pub struct Launch {
    pub args: Vec<String>,
    /// The arguments that open its last session in this folder again.
    pub resume: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Arguments for one more call of the program once the run is over, to stop what it left running.
    pub after: Vec<String>,
    /// Codex: before it opens its session again, the session is archived and unarchived with its own commands.
    pub archive: bool,
}

pub enum Source {
    Npm(&'static str),
    /// A GitHub repo whose releases carry `<bin>-<os>-<arch>` archives.
    Github(&'static str),
    /// Google's update server, which only hands out its newest build.
    Antigravity,
    /// A server with `latest.txt` and `v<version>/<bin>-<os>-<arch>.tar.gz`, as Rust names systems (fx.sh).
    Releases(&'static str),
}

pub struct Harness {
    /// The name Kairos gives it in events.
    pub id: &'static str,
    pub source: Source,
    pub bin: &'static str,
    /// What it writes that Kairos reads, under the home folder.
    pub stores: &'static [&'static str],
    /// Everything it keeps under the home folder, settings and caches too.
    pub state: &'static [&'static str],
    pub first_run: &'static [Rule],
    /// Any of these on a still screen means the prompt box is up.
    pub ready: &'static [&'static str],
    pub during: &'static [Rule],
    /// The first version that writes down the permission prompts it showed and the pastes it put a placeholder for.
    /// Only Claude Code asks before a command outside its allow list, the others run with approvals off.
    pub marks_since: Option<&'static str>,
    /// It writes down when the person pressed Esc. agy doesn't, so Kairos ends that turn at the last step it saw.
    pub writes_esc: bool,
    /// Its log names its own version. Pi's doesn't.
    pub writes_version: bool,
    /// Its log has the lines of a whole-file write.
    pub counts_writes: bool,
    /// It edits only a file it has read in this session, so each scripted edit takes a read too.
    pub reads_first: bool,
    /// It gives each tool call an id of its own (Freebuff), so the model counts its steps by the answers it got.
    pub renames_calls: bool,
    /// A prompt sent while it works goes into the running task, which then has one reply for all of them. The others run
    /// it after the task as a turn of its own.
    pub steers: bool,
    pub prepare: fn(home: &Path, project: &Path, model_url: &str, version: &str) -> Result<Launch>,
}

pub const ALL: &[Harness] = &[
    Harness {
        id: "claude-code",
        source: Source::Npm("@anthropic-ai/claude-code"),
        bin: "claude",
        stores: &[".claude/projects", ".claude/history.jsonl"],
        state: &[".claude", ".claude.json"],
        first_run: &[
            (&["Choose the text style"], &[ENTER]),
            (&["Press Enter to continue"], &[ENTER]),
            (&["❯ No, exit", "Yes, I trust this folder"], &[DOWN]),
            (&["❯ Yes, I trust this folder"], &[ENTER]),
            (&["Do you trust the files in this folder?", "❯ 1. Yes, proceed"], &[ENTER]),
            // Asked when a session is opened again. Auto mode needs Anthropic's own servers.
            (&["❯ No, keep accept edits"], &[ENTER]),
            (&["Make auto mode your default permission mode?", "❯ Yes, set auto mode"], &[DOWN]),
            // Asked in Apple's Terminal, where it would change the terminal's own settings.
            (&["❯ 2. No, maybe later with /terminal-setup"], &[ENTER]),
            (&["No, maybe later with /terminal-setup"], &[DOWN]),
        ],
        ready: &["shift+tab to cycle", "? for shortcuts"],
        during: &[
            (&["Do you want to proceed?", "❯ No"], &[DOWN]),
            (&["Do you want to proceed?", "❯ Yes"], &[ENTER]),
            (&["Do you want to proceed?", "❯ 1. Yes"], &[ENTER]),
        ],
        // 2.0 keeps no record of a permission prompt, and puts a 20 line paste in the prompt as it is.
        marks_since: Some("2.1.0"),
        writes_esc: true,
        writes_version: true,
        counts_writes: true,
        reads_first: false,
        renames_calls: false,
        steers: false,
        prepare: claude,
    },
    Harness {
        id: "codex",
        source: Source::Npm("@openai/codex"),
        bin: "codex",
        stores: &[".codex/sessions"],
        state: &[".codex"],
        // It looks for a newer version in the background and offers it the next time it opens.
        first_run: &[(&["Trust and continue"], &[ENTER]), (&["Update available", "esc skip"], &[ESC])],
        ready: &["? for shortcuts"],
        during: &[],
        marks_since: None,
        writes_esc: true,
        writes_version: true,
        counts_writes: true,
        reads_first: false,
        renames_calls: false,
        steers: true,
        prepare: codex,
    },
    Harness {
        id: "opencode",
        source: Source::Github("sst/opencode"),
        bin: "opencode",
        stores: &[".local/share/opencode/opencode.db", ".local/share/opencode/opencode.db-wal", ".local/share/opencode/opencode.db-shm"],
        state: &[".config/opencode", ".local/share/opencode", ".local/state/opencode", ".cache/opencode"],
        // After an update it opens with its release notes.
        first_run: &[(&["What's new in"], &[ENTER])],
        ready: &["ctrl+p commands"],
        during: &[],
        marks_since: None,
        writes_esc: true,
        writes_version: true,
        counts_writes: true,
        reads_first: false,
        renames_calls: false,
        steers: false,
        prepare: opencode,
    },
    Harness {
        id: "antigravity",
        source: Source::Antigravity,
        bin: "agy",
        stores: &[".gemini/antigravity-cli/brain", ".gemini/antigravity-cli/cli.log"],
        state: &[".gemini"],
        first_run: &[
            (&["Choose your color scheme", "[Next]"], &[ENTER]),
            (&["Terms of Service", "Done"], &[ENTER]),
            (&["Do you trust the contents of this project?", "> Yes, I trust this folder"], &[ENTER]),
        ],
        ready: &["? for shortcuts"],
        during: &[],
        marks_since: None,
        writes_esc: false,
        writes_version: true,
        counts_writes: true,
        reads_first: false,
        renames_calls: false,
        steers: false,
        prepare: antigravity,
    },
    Harness {
        id: "copilot-cli",
        source: Source::Npm("@github/copilot"),
        bin: "copilot",
        stores: &[".copilot/session-state"],
        state: &[".copilot"],
        // In VS Code's terminal it offers to add a Shift+Enter key binding to VS Code's settings, "No" picked already.
        first_run: &[(&["Confirm folder trust", "❯ 1. Yes"], &[ENTER]), (&["Set up terminal for multi-line input", "❯ 2. No"], &[ENTER])],
        ready: &["/ commands · ? help"],
        during: &[],
        marks_since: None,
        writes_esc: true,
        writes_version: true,
        counts_writes: true,
        reads_first: false,
        renames_calls: false,
        steers: false,
        prepare: copilot,
    },
    // VS Code's own chat, which runs on the Copilot CLI's runtime. Only the vscode app uses it.
    Harness {
        id: "copilot",
        source: Source::Npm("@github/copilot"),
        bin: "copilot",
        stores: &[".copilot/session-state"],
        state: &[".copilot"],
        first_run: &[],
        ready: &[],
        during: &[],
        marks_since: None,
        writes_esc: true,
        writes_version: true,
        counts_writes: true,
        reads_first: false,
        renames_calls: false,
        steers: false,
        prepare: copilot,
    },
    Harness {
        id: "pi",
        source: Source::Npm("@earendil-works/pi-coding-agent"),
        bin: "pi",
        stores: &[".pi/agent/sessions"],
        state: &[".pi"],
        // 1.9 opens on an ad for a paid add-on first.
        first_run: &[(&["Trust project folder?", "→ Trust"], &[ENTER]), (&["enter to sign up", "escape to return"], &[ESC])],
        // The footer under its prompt box, with the context used of the model's 128k.
        ready: &["/128k"],
        during: &[],
        marks_since: None,
        writes_esc: true,
        writes_version: false,
        counts_writes: false,
        reads_first: false,
        renames_calls: false,
        steers: false,
        prepare: pi,
    },
    Harness {
        id: "qwen-code",
        source: Source::Npm("@qwen-code/qwen-code"),
        bin: "qwen",
        stores: &[".qwen/projects"],
        state: &[".qwen"],
        first_run: &[],
        ready: &["Type your message or @path/to/file"],
        during: &[],
        marks_since: None,
        writes_esc: false,
        writes_version: false,
        counts_writes: true,
        reads_first: true,
        renames_calls: false,
        steers: false,
        prepare: qwen,
    },
    Harness {
        id: "gemini-cli",
        source: Source::Npm("@google/gemini-cli"),
        bin: "gemini",
        stores: &[".gemini/tmp"],
        state: &[".gemini"],
        first_run: &[],
        ready: &["Type your message or @path/to/file"],
        during: &[],
        marks_since: None,
        writes_esc: false,
        writes_version: false,
        counts_writes: true,
        reads_first: false,
        renames_calls: false,
        steers: false,
        prepare: gemini,
    },
    Harness {
        id: "freebuff",
        source: Source::Npm("freebuff"),
        bin: "freebuff",
        stores: &[".config/manicode/projects"],
        state: &[".config/manicode", ".config/freebuff"],
        first_run: &[],
        ready: &["Enter a coding task or / for commands"],
        during: &[],
        marks_since: None,
        writes_esc: true,
        writes_version: true,
        counts_writes: true,
        reads_first: false,
        renames_calls: true,
        steers: false,
        prepare: freebuff,
    },
    Harness {
        id: "fx",
        source: Source::Releases("https://releases.fx.sh"),
        bin: "fx",
        stores: &[".fx/sessions"],
        state: &[".fx"],
        first_run: &[],
        // The footer under its prompt box, with the permission mode and the model.
        ready: &["full access · test-model"],
        during: &[],
        marks_since: None,
        writes_esc: true,
        // It names its version after a session's first reply.
        writes_version: false,
        counts_writes: true,
        reads_first: false,
        renames_calls: false,
        steers: true,
        prepare: fx,
    },
];

const ANTIGRAVITY: &str = "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests";

fn vars(env: &[(&str, &str)]) -> Vec<(String, String)> {
    env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

fn claude(home: &Path, _project: &Path, model_url: &str, _version: &str) -> Result<Launch> {
    let dir = home.join(".claude");
    fs::create_dir_all(&dir)?;
    // Auto mode needs Anthropic's own servers, so the lab runs in accept edits and allows the scripted git commands.
    let settings = json!({ "permissions": { "defaultMode": "acceptEdits", "allow": ["Bash(git add:*)", "Bash(git commit:*)", "Bash(git init:*)", "Bash(cd:*)"] } });
    fs::write(dir.join("settings.json"), serde_json::to_string_pretty(&settings)?)?;
    let env = [
        ("ANTHROPIC_BASE_URL", model_url),
        ("ANTHROPIC_AUTH_TOKEN", "lab"),
        ("DISABLE_AUTOUPDATER", "1"),
        ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
    ];
    Ok(Launch { args: Vec::new(), resume: vec!["--continue".to_string()], env: vars(&env), after: Vec::new(), archive: false })
}

fn codex(home: &Path, project: &Path, model_url: &str, _version: &str) -> Result<Launch> {
    let dir = home.join(".codex");
    fs::create_dir_all(&dir)?;
    // The folder is trusted up front, the way Codex itself saves it: its trust question comes up seconds after the
    // prompt on a slow machine, and typing would land in it. A second project in the same run adds its own.
    let path = dir.join("config.toml");
    let mut config = fs::read_to_string(&path).unwrap_or_else(|_| {
        format!(
            "model = \"gpt-5.1-codex\"\nmodel_provider = \"lab\"\napproval_policy = \"never\"\nsandbox_mode = \"danger-full-access\"\n\n\
             [model_providers.lab]\nname = \"lab\"\nbase_url = \"{model_url}/v1\"\nwire_api = \"responses\"\nenv_key = \"LAB_KEY\"\n"
        )
    });
    config += &format!("\n[projects.'{}']\ntrust_level = \"trusted\"\n", project.display());
    fs::write(&path, config)?;
    Ok(Launch { args: Vec::new(), resume: vec!["resume".to_string(), "--last".to_string()], env: vars(&[("LAB_KEY", "lab")]), after: Vec::new(), archive: true })
}

fn opencode(home: &Path, _project: &Path, model_url: &str, version: &str) -> Result<Launch> {
    let dir = home.join(".config").join("opencode");
    fs::create_dir_all(&dir)?;
    let base = format!("{model_url}/v1");
    let models = json!({ "test-model": {} });
    // 2.x renamed the provider keys and runs a background server that outlives the window.
    let (config, args, after) = if version.starts_with("1.") {
        let lab = json!({ "npm": "@ai-sdk/openai-compatible", "options": { "baseURL": base, "apiKey": "lab" }, "models": models });
        (json!({ "model": "lab/test-model", "provider": { "lab": lab } }), vec![], vec![])
    } else {
        let lab = json!({ "package": "@opencode/ai/providers/openai-compatible", "settings": { "baseURL": base }, "env": ["LAB_KEY"], "models": models });
        // `opencode serve`, which apps like T3 Code start, still reads only the 1.x keys and drops the 2.x ones.
        let old = json!({ "npm": "@ai-sdk/openai-compatible", "options": { "baseURL": base, "apiKey": "lab" }, "models": models });
        let config = json!({ "model": "lab/test-model", "providers": { "lab": lab }, "provider": { "lab": old } });
        (config, vec!["--auto".to_string()], vec!["service".to_string(), "stop".to_string()])
    };
    fs::write(dir.join("opencode.json"), serde_json::to_string_pretty(&config)?)?;
    let resume = args.iter().cloned().chain(["--continue".to_string()]).collect();
    Ok(Launch { args, resume, env: vars(&[("LAB_KEY", "lab")]), after, archive: false })
}

fn copilot(_home: &Path, _project: &Path, model_url: &str, _version: &str) -> Result<Launch> {
    // Offline on a model of its own it needs no GitHub sign-in. A well-known model name gets it the right tools. People use
    // reasoning models through the Responses API, which it logs in a message per reasoning step.
    let base = format!("{model_url}/think/v1");
    let env = [
        ("COPILOT_OFFLINE", "true"),
        ("COPILOT_PROVIDER_BASE_URL", base.as_str()),
        ("COPILOT_PROVIDER_TYPE", "openai"),
        ("COPILOT_PROVIDER_WIRE_API", "responses"),
        ("COPILOT_MODEL", "gpt-5"),
    ];
    let args = vec!["--allow-all-tools".to_string()];
    Ok(Launch { args: args.clone(), resume: args.into_iter().chain(["--continue".to_string()]).collect(), env: vars(&env), after: Vec::new(), archive: false })
}

fn pi(home: &Path, _project: &Path, model_url: &str, _version: &str) -> Result<Launch> {
    let dir = home.join(".pi").join("agent");
    fs::create_dir_all(&dir)?;
    let lab = json!({ "baseUrl": format!("{model_url}/v1"), "api": "openai-completions", "apiKey": "lab", "models": [{ "id": "test-model" }] });
    fs::write(dir.join("models.json"), serde_json::to_string_pretty(&json!({ "providers": { "lab": lab } }))?)?;
    fs::write(dir.join("settings.json"), serde_json::to_string_pretty(&json!({ "defaultProvider": "lab", "defaultModel": "test-model" }))?)?;
    // Offline it fetches no model list or tools at start.
    let env = [("PI_OFFLINE", "1"), ("PI_SKIP_VERSION_CHECK", "1"), ("PI_TELEMETRY", "0")];
    Ok(Launch { args: Vec::new(), resume: vec!["--continue".to_string()], env: vars(&env), after: Vec::new(), archive: false })
}

fn qwen(home: &Path, _project: &Path, model_url: &str, _version: &str) -> Result<Launch> {
    let dir = home.join(".qwen");
    fs::create_dir_all(&dir)?;
    // Picking the OpenAI kind of key up front keeps it from asking how to sign in.
    let settings = json!({ "security": { "auth": { "selectedType": "openai" } }, "model": { "name": "test-model" } });
    fs::write(dir.join("settings.json"), serde_json::to_string_pretty(&settings)?)?;
    let base = format!("{model_url}/v1");
    let env = [("OPENAI_API_KEY", "lab"), ("OPENAI_BASE_URL", base.as_str()), ("OPENAI_MODEL", "test-model")];
    let args = vec!["--yolo".to_string()];
    let resume = args.iter().cloned().chain(["--continue".to_string()]).collect();
    Ok(Launch { args, resume, env: vars(&env), after: Vec::new(), archive: false })
}

fn gemini(home: &Path, project: &Path, model_url: &str, _version: &str) -> Result<Launch> {
    let dir = home.join(".gemini");
    fs::create_dir_all(&dir)?;
    // The folder is trusted up front, the way it saves the answer: after the question it restarts, and the old question
    // stays on screen above the new prompt.
    let path = dir.join("trustedFolders.json");
    let mut trusted: Value = fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_else(|| json!({}));
    trusted[project.to_string_lossy().as_ref()] = json!("TRUST_FOLDER");
    fs::write(&path, serde_json::to_string_pretty(&trusted)?)?;
    // A key picked up front keeps it from asking how to sign in, and the base URL sends it to the lab's model.
    let settings = json!({ "security": { "auth": { "selectedType": "gemini-api-key" } }, "general": { "disableAutoUpdate": true } });
    fs::write(dir.join("settings.json"), serde_json::to_string_pretty(&settings)?)?;
    // It runs headless, with no prompt, when it thinks it's in CI, and a person's computer never is.
    let env = [("GEMINI_API_KEY", "lab"), ("GOOGLE_GEMINI_BASE_URL", model_url), ("CI", "false"), ("GITHUB_ACTIONS", "false")];
    let args = vec!["--yolo".to_string()];
    let resume = args.iter().cloned().chain(["--resume".to_string(), "latest".to_string()]).collect();
    Ok(Launch { args, resume, env: vars(&env), after: Vec::new(), archive: false })
}

fn freebuff(home: &Path, _project: &Path, model_url: &str, _version: &str) -> Result<Launch> {
    // With a connection of the person's own picked it asks for no sign-in, and the connection reads its key from a
    // variable.
    let (id, at) = ("3f6b8a52-9c1d-4e7a-b0f2-5d4c3b2a1e0f", "2026-11-28T00:00:00.000Z");
    let connection = json!({
        "id": id, "revision": 1, "name": "lab", "provider": "openai-compatible", "model": "test-model",
        "baseUrl": format!("{model_url}/v1"), "credentialRef": "env:LAB_KEY", "createdAt": at, "updatedAt": at
    });
    let byok = home.join(".config").join("freebuff").join("byok");
    fs::create_dir_all(&byok)?;
    fs::write(byok.join("connections.json"), serde_json::to_string_pretty(&json!([connection]))?)?;
    let dir = home.join(".config").join("manicode");
    fs::create_dir_all(&dir)?;
    let settings = json!({ "byokConnection": { "id": id, "revision": 1, "provider": "openai-compatible", "model": "test-model" } });
    fs::write(dir.join("settings.json"), serde_json::to_string_pretty(&settings)?)?;
    // Freebuff blanks out the key wherever it shows up in a tool call, so it must be a word no script writes.
    Ok(Launch { args: Vec::new(), resume: vec!["--continue".to_string()], env: vars(&[("LAB_KEY", "fb-key-7Qz3x")]), after: Vec::new(), archive: false })
}

fn fx(home: &Path, _project: &Path, model_url: &str, _version: &str) -> Result<Launch> {
    let dir = home.join(".fx");
    fs::create_dir_all(&dir)?;
    // A connection of the person's own needs no sign-in.
    let lab = json!({
        "protocol": "openai-chat-completions", "base_url": format!("{model_url}/v1"), "auth": { "type": "none" },
        "model_metadata": { "test-model": { "context_window": 128000, "max_output_tokens": 4096, "supports_tool_use": true } }
    });
    let settings = json!({
        "provider": "lab", "providers": { "lab": lab }, "models": { "lab": "test-model" },
        "permission_mode": "full-access", "session_titles": false
    });
    fs::write(dir.join("settings.json"), serde_json::to_string_pretty(&settings)?)?;
    Ok(Launch { args: Vec::new(), resume: vec!["-c".to_string()], env: vars(&[("FX_AUTO_UPGRADE", "0")]), after: Vec::new(), archive: false })
}

fn antigravity(_home: &Path, _project: &Path, model_url: &str, _version: &str) -> Result<Launch> {
    // Its enterprise gateway mode talks chat completions to any server, with no Google sign-in.
    let env = [
        ("AGY_LLM_GATEWAY_URL", model_url),
        ("AGY_LLM_GATEWAY_API_KEY", "lab"),
        ("AGY_LLM_GATEWAY_WIRE_PROTOCOL", "openai"),
        ("AGY_LLM_GATEWAY_MODELS", "lab-model"),
        ("AGY_CLI_DISABLE_AUTO_UPDATE", "1"),
    ];
    let args = vec!["--dangerously-skip-permissions".to_string()];
    let resume = args.iter().cloned().chain(["--continue".to_string()]).collect();
    Ok(Launch { args, resume, env: vars(&env), after: Vec::new(), archive: false })
}

/// Google's manifest of the newest agy for `os` and `arch`.
pub fn antigravity_manifest_for(os: &str, arch: &str) -> Result<Value> {
    let os = match os {
        "macos" => "darwin",
        other => other,
    };
    let url = format!("{ANTIGRAVITY}/{os}_{}.json", if arch == "aarch64" { "arm64" } else { "amd64" });
    serde_json::from_str(&output(Command::new("curl").args(["-fsSL", "--retry", "3", &url]))?).context("agy's manifest")
}

/// Google's manifest of the newest agy for this machine.
fn antigravity_manifest() -> Result<Value> {
    antigravity_manifest_for(OS, ARCH)
}

pub fn find(id: &str) -> Result<&'static Harness> {
    match ALL.iter().find(|h| h.id == id) {
        Some(h) => Ok(h),
        None => bail!("no harness {id:?}, the lab knows: {}", ALL.iter().map(|h| h.id).collect::<Vec<_>>().join(", ")),
    }
}

/// The highest release of a GitHub repo that is not a pre-release, within one major version if given.
pub fn newest_release(repo: &str, major: Option<&str>) -> Result<String> {
    let all = output(&mut github(&format!("https://api.github.com/repos/{repo}/releases?per_page=100")))?;
    let all: Value = serde_json::from_str(&all).context("GitHub's releases")?;
    let numbers = |r: &Value| -> Option<Vec<u64>> {
        if r["prerelease"] == true || r["draft"] == true {
            return None;
        }
        let n: Vec<u64> = r["tag_name"].as_str()?.strip_prefix('v')?.split('.').map(str::parse).collect::<Result<_, _>>().ok()?;
        (n.len() == 3 && major.is_none_or(|m| n[0].to_string() == m)).then_some(n)
    };
    let top = all.as_array().into_iter().flatten().filter_map(numbers).max().unwrap_or_default();
    Ok(top.iter().map(u64::to_string).collect::<Vec<_>>().join("."))
}

/// curl for a GitHub URL. Runners share addresses, and GitHub turns away their unsigned requests.
pub fn github(url: &str) -> Command {
    let mut curl = Command::new("curl");
    curl.args(["-fsSL", "--retry", "3"]);
    if let Ok(token) = std::env::var("GITHUB_TOKEN") {
        curl.args(["-H", &format!("Authorization: Bearer {token}")]);
    }
    curl.arg(url);
    curl
}

pub fn output(cmd: &mut Command) -> Result<String> {
    let out = cmd.output().with_context(|| format!("running {:?}", cmd.get_program()))?;
    if !out.status.success() {
        bail!("{:?} failed: {}", cmd.get_program(), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn npm() -> Command {
    Command::new(if cfg!(windows) { "npm.cmd" } else { "npm" })
}

impl Harness {
    pub fn marks(&self, version: &str) -> bool {
        let n = |v: &str| v.split('.').map(|p| p.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
        self.marks_since.is_some_and(|since| n(version) >= n(since))
    }

    /// `latest` is what the harness hands out as its newest, `2.x` the highest 2 it has released.
    pub fn newest(&self, want: &str) -> Result<String> {
        let major = want.strip_suffix(".x");
        let version = match (&self.source, major) {
            (Source::Npm(package), None) => output(npm().args(["view", package, "version"]))?,
            (Source::Npm(package), Some(m)) => {
                let all = output(npm().args(["view", &format!("{package}@{m}"), "version", "--json"]))?;
                match serde_json::from_str(&all).context("npm's version list")? {
                    Value::Array(a) => a.last().and_then(Value::as_str).unwrap_or_default().to_string(),
                    one => one.as_str().unwrap_or_default().to_string(),
                }
            }
            (Source::Github(repo), _) => newest_release(repo, major)?,
            (Source::Antigravity, _) => antigravity_manifest()?["version"].as_str().unwrap_or_default().to_string(),
            (Source::Releases(base), None) => output(Command::new("curl").args(["-fsSL", "--retry", "3", &format!("{base}/latest.txt")]))?.trim_start_matches('v').to_string(),
            (Source::Releases(_), Some(_)) => bail!("{} only names its newest version", self.id),
        };
        if version.is_empty() {
            bail!("could not find the newest {} for {want:?}", self.id);
        }
        Ok(version)
    }

    /// Installs one exact version into its own folder and gives back the program and the version.
    pub fn install(&self, version: &str, tools: &Path) -> Result<(PathBuf, String)> {
        let version = if version == "latest" || version.ends_with(".x") { self.newest(version)? } else { version.to_string() };
        let dir = tools.join(format!("{}-{version}", self.id));
        let bin = match self.source {
            Source::Npm(_) => dir.join("node_modules").join(".bin").join(if cfg!(windows) { format!("{}.cmd", self.bin) } else { self.bin.to_string() }),
            Source::Github(_) | Source::Antigravity | Source::Releases(_) => dir.join(if cfg!(windows) { format!("{}.exe", self.bin) } else { self.bin.to_string() }),
        };
        if bin.exists() {
            return Ok((bin, version));
        }
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        match self.source {
            Source::Npm(package) => {
                let spec = format!("{package}@{version}");
                output(npm().args(["install", "--no-audit", "--no-fund", "--loglevel", "error", "--prefix"]).arg(&dir).arg(&spec))?;
            }
            Source::Github(repo) => {
                let (os, ext) = match OS {
                    "linux" => ("linux", "tar.gz"),
                    "macos" => ("darwin", "zip"),
                    _ => ("windows", "zip"),
                };
                let asset = format!("{}-{os}-{}.{ext}", self.bin, if ARCH == "aarch64" { "arm64" } else { "x64" });
                let url = format!("https://github.com/{repo}/releases/download/v{version}/{asset}");
                output(Command::new("curl").args(["-fsSL", "--retry", "3", "-o"]).arg(dir.join(&asset)).arg(&url)).with_context(|| url.clone())?;
                output(Command::new("tar").arg("-xf").arg(dir.join(&asset)).arg("-C").arg(&dir))?;
                fs::remove_file(dir.join(&asset))?;
            }
            Source::Releases(base) => {
                let url = format!("{base}/v{version}/{}-{OS}-{ARCH}.tar.gz", self.bin);
                let archive = dir.join("release.tar.gz");
                output(Command::new("curl").args(["-fsSL", "--retry", "3", "-o"]).arg(&archive).arg(&url)).with_context(|| url.clone())?;
                output(Command::new("tar").arg("-xzf").arg(&archive).arg("-C").arg(&dir))?;
                fs::remove_file(&archive)?;
            }
            Source::Antigravity => {
                let manifest = antigravity_manifest()?;
                if manifest["version"] != version.as_str() {
                    bail!("Google only hands out the newest agy, {}, not {version}", manifest["version"]);
                }
                let url = manifest["url"].as_str().context("agy's manifest has no url")?;
                if url.ends_with(".exe") {
                    output(Command::new("curl").args(["-fsSL", "--retry", "3", "-o"]).arg(&bin).arg(url))?;
                } else {
                    let archive = dir.join("agy.tar.gz");
                    output(Command::new("curl").args(["-fsSL", "--retry", "3", "-o"]).arg(&archive).arg(url))?;
                    output(Command::new("tar").arg("-xzf").arg(&archive).arg("-C").arg(&dir).arg("antigravity"))?;
                    fs::rename(dir.join("antigravity"), &bin)?;
                    fs::remove_file(&archive)?;
                }
            }
        }
        if !bin.exists() {
            bail!("installed {} {version} but there is no {}", self.id, bin.display());
        }
        Ok((bin, version))
    }
}
