<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="./assets/logo-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="./assets/logo.svg" />
    <img src="./assets/logo.svg" alt="Kairos logo" width="110" />
  </picture>
  <br />
  Kairos
</h1>
<h3 align="center">Track your coding time in the AI era</h3>
<div align="center">
  <a href="https://kairos.hackclub.com"><img alt="Website" src="https://img.shields.io/badge/web-kairos.hackclub.com-3a33a3?style=flat"></a>
  <a href="https://github.com/hackclub/kairos/releases/latest"><img alt="GitHub Release" src="https://img.shields.io/github/v/release/hackclub/kairos?logo=github&label=Latest%20Release"></a>
  <a href="https://github.com/hackclub/kairos/stargazers"><img alt="GitHub Stars" src="https://img.shields.io/github/stars/hackclub/kairos?style=flat&logo=github&label=Stars&color=yellow"></a>
  <a href="LICENSE"><img alt="License" src="https://img.shields.io/github/license/hackclub/kairos?label=License"></a>
</div>

<br />

<img src="./assets/dashboard.png" alt="The Kairos dashboard" />

Normal time trackers fall apart once you use an AI agent. Either they miss all the time you spend writing prompts, reading diffs, and testing your app, or they count only 20 minutes of Claude looping while you're on your phone.

Kairos splits every session into **focus time** (you actually working) and **agent time** (the AI running on its own).

## Features

- **Focus time vs. agent time**: counts prompting, reading replies, editing code, terminal, and testing separately from unattended agent runs.
- **Works with your AI tools**: reads session logs from Claude Code, Codex, Cursor, GitHub Copilot, Antigravity, Gemini CLI, Cline, Roo Code, Kilo, opencode, T3 Code, Amp, Freebuff, Qwen Code, Pi, Hermes Agent, and fx, plus any editor or terminal.

> [!TIP]
> **Already using Hackatime/WakaTime?** You don't need to switch, Editor heartbeats pass through Kairos and get forwarded right back to Hackatime (or wherever they went before) so you can use both just fine!


## Install

Installs for your user only and it starts on login, during installation it will open your browser to link your Hack Club account, once it's done, open a new terminal afterward to use `kairos` :)

**Windows (PowerShell)**
```powershell
irm https://kairos.hackclub.com/install.ps1 | iex
```

**macOS & Linux**
```sh
curl -fsSL https://kairos.hackclub.com/install.sh | sh
```

## How it works

`kairosd` is a tiny Rust daemon that watches local coding signals: AI tool logs, WakaTime/Hackatime editor heartbeats, terminal activity, and optional `localhost` browser testing. It syncs only the metadata needed to add up your hours, keeping active focus time separate from unattended agent runs.

## For Hack Club programs

Running a Hack Club program (e.g a YSWS) or building an app that reads coding time from Hackatime? Kairos implements Hackatime's public read API, so switching is mostly pointing your base URL at `https://kairos.hackclub.com/api/v1` with an API key. If someone also codes on another computer with only Hackatime (or hasn't installed Kairos yet), Kairos merges their Hackatime hours and deduplicates overlaps automatically. For full API docs, go to -> [kairos.hackclub.com/docs](https://kairos.hackclub.com/docs).

## Privacy

Kairos is built by privacy nerds, so we care a lot about keeping your stuff on your machine. The only things sent to the server are the bare minimum to add up your hours: timestamps, counts, project names, in-project file paths, the names of supported AI apps you use, and whether you use ssh, + country/ISP on uploads and optional token/model counts if you enable token stats. Your code, prompts, AI replies, window titles, URLs, and keystrokes never leave your computer, and Kairos never takes screenshots. If you haven't had a coding app open for a few minutes, it stops checking whether you're at your computer until you open one again.

- `kairos exclude <folder>` ignores a folder completely.
- `kairos pause [30m|1h|2h|tomorrow]` / `kairos resume` pauses and resumes tracking anytime.
- `kairos uninstall` removes Kairos (and only the plugins it installed) while keeping your local data.

## Agents on a server (beta)

Run Claude Code, Codex, Antigravity, OpenCode or Kilo on a Linux server? Turn it on in your [settings](https://kairos.hackclub.com/settings#servers).

When you `ssh` or `mosh` into a server, Kairos signs in there too, and tracks it if you run an agent there. It copies the agents' logs to your device, and what's sent to Kairos stays the same as for agents you run locally.

It works in a normal terminal, with an ssh key that signs in without a password. The terminal inside VS Code and other editors isn't supported yet.

- `kairos remote remove HOST` leaves a server alone.

## Self-hosting

Copy `deploy/.env.example` to `deploy/.env`, fill it in, and run `deploy/deploy.sh`. It builds the server and starts it with Postgres via Docker Compose. Sign-in uses Hack Club Auth.

## Development

Rust everywhere. Server pages are plain HTML, CSS, and JS with no framework.

```text
crates/core       events, credit rules, AI tool log readers
crates/agent      kairosd background daemon
crates/cli        kairos CLI
crates/server     web app and API
crates/sim        simulated users for testing credit rules
crates/release    signs release builds
extension/        optional localhost browser extension
packaging/        install scripts, GNOME Shell extension
```

```sh
KAIROS_TEST_DATABASE_URL=postgres://user:pass@localhost/db cargo test --workspace
```

Server tests spin up a fresh schema per test in that database.

## License

[AGPL-3.0](LICENSE)