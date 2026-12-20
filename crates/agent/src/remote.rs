use std::collections::HashMap;
use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use crate::classify::Procs;

const MAX_INCLUDE_DEPTH: usize = 2;
const MAX_CONFIG_FILES: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remote {
    pub target: String,
    pub resolved: Vec<String>,
}

impl Remote {
    #[allow(dead_code)]
    pub fn candidates(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.target.as_str()).chain(self.resolved.iter().map(String::as_str))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalRemote {
    Interactive(Remote),
    NonInteractive,
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    pub id: i64,
    pub name: String,
    pub host: Option<String>,
}

fn is_ssh(name: &str, comm: &str) -> bool {
    name == "ssh" || comm == "ssh"
}

fn is_mosh(name: &str, comm: &str) -> bool {
    name == "mosh-client" || comm == "mosh-client"
}

fn default_ssh_config(home: Option<&Path>) -> Option<PathBuf> {
    Some(home?.join(".ssh").join("config"))
}

pub fn in_terminal<P: Procs>(p: &P, desc: &[(u32, usize)]) -> Option<TerminalRemote> {
    let home = dirs::home_dir();
    in_terminal_with(p, desc, default_ssh_config(home.as_deref()).as_deref(), home.as_deref())
}

fn in_terminal_with<P: Procs>(p: &P, desc: &[(u32, usize)], default_cfg: Option<&Path>, home: Option<&Path>) -> Option<TerminalRemote> {
    let mut best: Option<(usize, u32, Remote)> = None;
    for &(pid, depth) in desc {
        let (name, comm) = (p.name(pid), p.comm(pid));
        let found = if is_mosh(&name, &comm) {
            parse_mosh(&p.cmdline(pid), default_cfg, home)
        } else if is_ssh(&name, &comm) {
            parse_ssh(&p.cmdline(pid), default_cfg, home)
        } else {
            continue;
        };
        if let Some(remote) = found {
            if best.as_ref().is_none_or(|(d, id, _)| (depth, pid) > (*d, *id)) {
                best = Some((depth, pid, remote));
            }
        }
    }
    if let Some((_, _, remote)) = best {
        return Some(TerminalRemote::Interactive(remote));
    }
    let deepest = desc.iter().max_by_key(|&&(c, d)| (d, c)).map(|&(c, _)| c)?;
    let (name, comm) = (p.name(deepest), p.comm(deepest));
    (is_ssh(&name, &comm) || is_mosh(&name, &comm)).then_some(TerminalRemote::NonInteractive)
}

fn ssh_takes_arg(c: char) -> bool {
    matches!(c, 'B' | 'b' | 'c' | 'D' | 'E' | 'e' | 'F' | 'I' | 'i' | 'J' | 'L' | 'l' | 'm' | 'O' | 'o' | 'P' | 'p' | 'Q' | 'R' | 'S' | 'W' | 'w')
}

fn ssh_non_interactive(c: char) -> bool {
    matches!(c, 'N' | 'n' | 'f' | 'G' | 'O' | 'Q' | 's' | 'T' | 'V' | 'W')
}

fn parse_ssh_option(opt: &str) -> Option<(&str, &str)> {
    let opt = opt.trim();
    let eq = opt.find('=');
    let ws = opt.find(|c: char| c.is_ascii_whitespace());
    let (key, val) = match (eq, ws) {
        (Some(e), Some(w)) if e < w => (&opt[..e], &opt[e + 1..]),
        (Some(e), None) => (&opt[..e], &opt[e + 1..]),
        (_, Some(w)) => (&opt[..w], &opt[w + 1..]),
        (None, None) => return None,
    };
    let val = val.trim().trim_matches('"').trim_matches('\'');
    (!key.is_empty() && !val.is_empty()).then_some((key, val))
}

fn parse_ssh(args: &[String], default_cfg: Option<&Path>, home: Option<&Path>) -> Option<Remote> {
    if args.len() < 2 {
        return None;
    }
    let mut hostname_opt: Option<String> = None;
    let mut config_file: Option<PathBuf> = None;
    let mut skip_config = false;
    let mut request_tty: Option<bool> = None;
    let mut dest: Option<&str> = None;
    let mut has_command = false;

    let mut i = 1;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            dest = args.get(i + 1).map(String::as_str);
            has_command = i + 2 < args.len();
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            dest = Some(arg);
            has_command = i + 1 < args.len();
            break;
        }
        let mut chars = arg[1..].chars();
        while let Some(c) = chars.next() {
            if ssh_non_interactive(c) {
                return None;
            }
            if c == 't' {
                request_tty = Some(true);
                continue;
            }
            if !ssh_takes_arg(c) {
                continue;
            }
            let rest = chars.as_str();
            let val = if !rest.is_empty() {
                rest
            } else {
                i += 1;
                args.get(i)?.as_str()
            };
            match c {
                'F' => {
                    if val.eq_ignore_ascii_case("none") {
                        skip_config = true;
                        config_file = None;
                    } else {
                        skip_config = false;
                        config_file = Some(expand_tilde(val, home));
                    }
                }
                'o' => {
                    if let Some((k, v)) = parse_ssh_option(val) {
                        match k.to_ascii_lowercase().as_str() {
                            "hostname" if hostname_opt.is_none() => hostname_opt = Some(v.to_string()),
                            "requesttty" if request_tty.is_none() => match v.to_ascii_lowercase().as_str() {
                                "yes" | "force" => request_tty = Some(true),
                                "no" => request_tty = Some(false),
                                _ => {}
                            },
                            "sessiontype" if v.eq_ignore_ascii_case("none") => return None,
                            "stdinnull" if v.eq_ignore_ascii_case("yes") => return None,
                            "forkafterauthentication" if v.eq_ignore_ascii_case("yes") => return None,
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            break;
        }
        i += 1;
    }

    let target = parse_destination(dest?)?;
    let cfg = if skip_config {
        SshConfig::default()
    } else {
        match config_file.as_deref().or(default_cfg) {
            Some(path) => resolve_ssh_config(path, &target, home),
            None => SshConfig::default(),
        }
    };
    let tty = request_tty.or(cfg.request_tty);
    if tty == Some(false) || (has_command && tty != Some(true)) {
        return None;
    }
    let mut resolved = Vec::new();
    if let Some(h) = hostname_opt.or(cfg.hostname) {
        let expanded = expand_hostname(&h, &target);
        if let Some(norm) = normalize_host(&expanded) {
            if norm != target {
                resolved.push(norm);
            }
        }
    }
    Some(Remote { target, resolved })
}

fn parse_mosh(args: &[String], default_cfg: Option<&Path>, home: Option<&Path>) -> Option<Remote> {
    if args.is_empty() {
        return None;
    }
    let mut embedded: Option<&str> = None;
    let mut pos: Vec<&str> = Vec::new();
    if let Some(a0) = args[0].strip_suffix('|') {
        if let Some((_, rest)) = a0.split_once(|c: char| c.is_ascii_whitespace()) {
            embedded = Some(rest.trim());
        }
    }
    let mut i = 1;
    while i < args.len() {
        let arg = args[i].as_str();
        if let Some(rest) = arg.strip_prefix("-#") {
            let inner = rest.trim().strip_suffix('|').unwrap_or(rest).trim();
            if !inner.is_empty() {
                embedded = Some(inner);
            }
            i += 1;
            continue;
        }
        if arg == "--" {
            pos.extend(args[i + 1..].iter().map(String::as_str));
            break;
        }
        if arg.starts_with('-') {
            i += 1;
            continue;
        }
        pos.push(arg);
        i += 1;
    }
    let ip = pos.first().and_then(|s| normalize_host(s));
    let target_from_cmd = embedded.and_then(parse_mosh_cmdline);
    let target = target_from_cmd.or_else(|| ip.clone())?;
    let mut resolved = Vec::new();
    if let Some(cfg_path) = default_cfg {
        let cfg = resolve_ssh_config(cfg_path, &target, home);
        if let Some(h) = cfg.hostname {
            let expanded = expand_hostname(&h, &target);
            if let Some(norm) = normalize_host(&expanded) {
                if norm != target {
                    resolved.push(norm);
                }
            }
        }
    }
    if let Some(addr) = ip {
        if addr != target && !resolved.iter().any(|r| r == &addr) {
            resolved.push(addr);
        }
    }
    Some(Remote { target, resolved })
}

/// Parses the original mosh arguments embedded in `mosh-client` via `"-# @cmdline |"`.
fn parse_mosh_cmdline(inner: &str) -> Option<String> {
    let tokens: Vec<&str> = inner.split_ascii_whitespace().collect();
    let mut i = 0;
    let mut in_ssh = false;
    while i < tokens.len() {
        let tok = tokens[i];
        if tok == "--" {
            return tokens.get(i + 1).and_then(|d| parse_destination(d));
        }
        if tok == "--ssh" {
            in_ssh = true;
            i += 2;
            continue;
        }
        if tok.starts_with("--ssh=") {
            in_ssh = true;
            i += 1;
            continue;
        }
        if matches!(tok, "-p" | "--port" | "--client" | "--server" | "--predict" | "--family" | "--bind-server" | "--experimental-remote-ip") {
            i += 2;
            continue;
        }
        if tok.starts_with("--") {
            in_ssh = false;
            i += 1;
            continue;
        }
        if tok.starts_with('-') && tok.len() > 1 {
            if in_ssh {
                let mut chars = tok[1..].chars();
                let mut consumes_next = false;
                while let Some(c) = chars.next() {
                    if ssh_takes_arg(c) {
                        if chars.as_str().is_empty() {
                            consumes_next = true;
                        }
                        break;
                    }
                }
                i += if consumes_next { 2 } else { 1 };
            } else {
                i += 1;
            }
            continue;
        }
        return parse_destination(tok);
    }
    None
}

fn parse_destination(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let rest = if s.get(..6).is_some_and(|p| p.eq_ignore_ascii_case("ssh://")) {
        let authority = s[6..].split('/').next()?;
        let hostport = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        if let Some(bracketed) = hostport.strip_prefix('[') {
            let end = bracketed.find(']')?;
            &bracketed[..end]
        } else if hostport.matches(':').count() == 1 {
            hostport.split_once(':')?.0
        } else {
            hostport
        }
    } else {
        if s.contains('/') {
            return None;
        }
        s.rsplit_once('@').map_or(s, |(_, h)| h)
    };
    normalize_host(rest)
}

fn normalize_host(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    if let Some(inner) = s.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
        s = inner;
    }
    let s = s.trim_end_matches('.');
    if s.is_empty() || s.len() > 253 {
        return None;
    }
    if !s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':')) {
        return None;
    }
    Some(s.to_ascii_lowercase())
}

fn expand_tilde(path: &str, home: Option<&Path>) -> PathBuf {
    if let Some(h) = home {
        if path == "~" {
            return h.to_path_buf();
        }
        if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
            return h.join(rest);
        }
    }
    PathBuf::from(path)
}

fn expand_hostname(template: &str, target: &str) -> String {
    let mut out = String::with_capacity(template.len());
    let mut chars = template.chars();
    while let Some(c) = chars.next() {
        if c == '%' {
            match chars.next() {
                Some('%') => out.push('%'),
                Some('h' | 'n') => out.push_str(target),
                Some(other) => {
                    out.push('%');
                    out.push(other);
                }
                None => out.push('%'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[derive(Debug, Default, PartialEq, Eq)]
struct SshConfig {
    hostname: Option<String>,
    request_tty: Option<bool>,
}

fn resolve_ssh_config(path: &Path, target: &str, home: Option<&Path>) -> SshConfig {
    let mut out = SshConfig::default();
    let mut budget = MAX_CONFIG_FILES;
    load_ssh_config(path, target, home, 0, &mut budget, &mut out);
    out
}

fn read_cached(path: &Path) -> Option<String> {
    static CACHE: Mutex<Option<HashMap<PathBuf, (SystemTime, u64, String)>>> = Mutex::new(None);
    let meta = fs::metadata(path).ok()?;
    let mtime = meta.modified().ok()?;
    let len = meta.len();
    let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    if let Some((saved_t, saved_len, text)) = map.get(path) {
        if *saved_t == mtime && *saved_len == len {
            return Some(text.clone());
        }
    }
    let text = fs::read_to_string(path).ok()?;
    if map.len() >= MAX_CONFIG_FILES {
        map.clear();
    }
    map.insert(path.to_path_buf(), (mtime, len, text.clone()));
    Some(text)
}

fn load_ssh_config(path: &Path, target: &str, home: Option<&Path>, depth: usize, budget: &mut usize, out: &mut SshConfig) {
    if depth > MAX_INCLUDE_DEPTH || *budget == 0 {
        return;
    }
    *budget -= 1;
    let Some(text) = read_cached(path) else { return };
    let base = path.parent();
    parse_ssh_config_text(&text, target, base, home, depth, budget, out);
}

fn parse_ssh_config_text(text: &str, target: &str, base: Option<&Path>, home: Option<&Path>, depth: usize, budget: &mut usize, out: &mut SshConfig) {
    let mut active = true;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, val)) = parse_ssh_option(line) else { continue };
        match key.to_ascii_lowercase().as_str() {
            "host" => active = host_patterns_match(val, target),
            "match" => active = val.eq_ignore_ascii_case("all"),
            "include" if active && depth < MAX_INCLUDE_DEPTH => {
                for pat in val.split_ascii_whitespace() {
                    let pat = pat.trim_matches('"').trim_matches('\'');
                    for file in expand_include(pat, base, home) {
                        load_ssh_config(&file, target, home, depth + 1, budget, out);
                    }
                }
            }
            "hostname" if active && out.hostname.is_none() => out.hostname = Some(val.to_string()),
            "requesttty" if active && out.request_tty.is_none() => match val.to_ascii_lowercase().as_str() {
                "yes" | "force" => out.request_tty = Some(true),
                "no" => out.request_tty = Some(false),
                _ => {}
            },
            _ => {}
        }
    }
}

fn expand_include(pattern: &str, base: Option<&Path>, home: Option<&Path>) -> Vec<PathBuf> {
    let expanded = expand_tilde(pattern, home);
    let full = if expanded.is_absolute() {
        expanded
    } else if let Some(b) = base {
        b.join(expanded)
    } else {
        expanded
    };
    let name = full.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if !name.contains(['*', '?']) {
        return full.is_file().then_some(full).into_iter().collect();
    }
    let Some(dir) = full.parent() else { return Vec::new() };
    let mut matches: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| wildcard_match(name, n)))
        .collect();
    matches.sort();
    matches
}

fn host_patterns_match(patterns: &str, target: &str) -> bool {
    let mut positive = false;
    for pat in patterns.split_ascii_whitespace() {
        if let Some(neg) = pat.strip_prefix('!') {
            if wildcard_match(neg, target) {
                return false;
            }
        } else if wildcard_match(pat, target) {
            positive = true;
        }
    }
    positive
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let (p, t) = (pattern.as_bytes(), text.as_bytes());
    let (mut pi, mut ti) = (0, 0);
    let (mut star, mut back) = (None, 0);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi].eq_ignore_ascii_case(&t[ti])) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star = Some(pi);
            pi += 1;
            back = ti;
        } else if let Some(s) = star {
            pi = s + 1;
            back += 1;
            ti = back;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

#[allow(dead_code)]
fn is_ignored_host(h: &str) -> bool {
    h.is_empty()
        || h == "localhost"
        || h == "localhost.localdomain"
        || h == "unknown"
        || h.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

#[allow(dead_code)]
fn short_label(h: &str) -> Option<&str> {
    if is_ignored_host(h) || h.parse::<IpAddr>().is_ok() {
        return None;
    }
    let label = h.split('.').next()?;
    (!label.is_empty() && !is_ignored_host(label) && !label.bytes().all(|b| b.is_ascii_digit())).then_some(label)
}

#[allow(dead_code)]
pub fn match_peer(remote: &Remote, peers: &[Peer]) -> Option<i64> {
    let cands: Vec<&str> = remote.candidates().filter(|h| !is_ignored_host(h)).collect();
    if cands.is_empty() {
        return None;
    }
    let peer_names: Vec<(i64, Vec<String>)> = peers
        .iter()
        .map(|p| {
            let mut names = Vec::new();
            for raw in std::iter::once(p.name.as_str()).chain(p.host.as_deref()) {
                if let Some(norm) = normalize_host(raw).filter(|h| !is_ignored_host(h)) {
                    if !names.contains(&norm) {
                        names.push(norm);
                    }
                }
            }
            (p.id, names)
        })
        .collect();

    let mut exact = Vec::new();
    for (id, names) in &peer_names {
        if cands.iter().any(|c| names.iter().any(|n| n == c)) && !exact.contains(id) {
            exact.push(*id);
        }
    }
    if exact.len() == 1 {
        return Some(exact[0]);
    }
    if exact.len() > 1 {
        return None;
    }

    let mut short = Vec::new();
    for (id, names) in &peer_names {
        let hit = cands.iter().any(|c| {
            let Some(cl) = short_label(c) else { return false };
            names.iter().any(|n| (c.contains('.') || n.contains('.')) && short_label(n) == Some(cl))
        });
        if hit && !short.contains(id) {
            short.push(*id);
        }
    }
    (short.len() == 1).then(|| short[0])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::{normalize, Tree};

    fn args(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| (*s).to_string()).collect()
    }

    struct Fake {
        tree: Tree,
        procs: HashMap<u32, (&'static str, Vec<String>)>,
    }

    impl Fake {
        fn new(list: &[(u32, u32, &'static str)]) -> Fake {
            let mut f = Fake { tree: Tree::default(), procs: HashMap::new() };
            for &(pid, ppid, name) in list {
                f.tree.insert(pid, ppid);
                f.procs.insert(pid, (name, Vec::new()));
            }
            f
        }

        fn args(mut self, pid: u32, xs: &[&str]) -> Fake {
            self.procs.get_mut(&pid).unwrap().1 = args(xs);
            self
        }
    }

    impl Procs for Fake {
        const TITLE_HINTS: bool = false;
        fn tree(&self) -> &Tree {
            &self.tree
        }
        fn name(&self, pid: u32) -> String {
            self.procs.get(&pid).map(|p| normalize(p.0)).unwrap_or_default()
        }
        fn exe(&self, _pid: u32) -> Option<PathBuf> {
            None
        }
        fn cwd(&self, _pid: u32) -> Option<PathBuf> {
            None
        }
        fn cmdline(&self, pid: u32) -> Vec<String> {
            self.procs.get(&pid).map(|p| p.1.clone()).unwrap_or_default()
        }
    }

    #[test]
    fn parses_interactive_ssh_destinations_and_options() {
        let ssh = |xs: &[&str]| parse_ssh(&args(xs), None, None);
        assert_eq!(ssh(&["ssh", "devbox"]), Some(Remote { target: "devbox".into(), resolved: vec![] }));
        assert_eq!(ssh(&["ssh.exe", "ada@DEVBOX.Example.COM."]), Some(Remote { target: "devbox.example.com".into(), resolved: vec![] }));
        assert_eq!(ssh(&["ssh", "-p", "2222", "-i", "/key", "root@62.238.122.54"]), Some(Remote { target: "62.238.122.54".into(), resolved: vec![] }));
        assert_eq!(ssh(&["ssh", "-p2222", "-l", "ada", "devbox"]), Some(Remote { target: "devbox".into(), resolved: vec![] }));
        assert_eq!(ssh(&["ssh", "-tAp2222", "devbox", "tmux", "attach"]), Some(Remote { target: "devbox".into(), resolved: vec![] }));
        assert_eq!(ssh(&["ssh", "-tt", "--", "devbox", "claude"]), Some(Remote { target: "devbox".into(), resolved: vec![] }));
        assert_eq!(ssh(&["ssh", "ssh://ada@devbox.example.com:2222"]), Some(Remote { target: "devbox.example.com".into(), resolved: vec![] }));
        assert_eq!(ssh(&["ssh", "ssh://ada@[2001:db8::1]:2222"]), Some(Remote { target: "2001:db8::1".into(), resolved: vec![] }));
        assert_eq!(ssh(&["ssh", "ada@corp@devbox"]), Some(Remote { target: "devbox".into(), resolved: vec![] }));
        assert_eq!(ssh(&["ssh", "-L", "8080:localhost:8080", "devbox"]), Some(Remote { target: "devbox".into(), resolved: vec![] }));
        assert_eq!(
            ssh(&["ssh", "-o", "HostName=devbox.internal", "-o", "RequestTTY=yes", "prod", "tmux", "a"]),
            Some(Remote { target: "prod".into(), resolved: vec!["devbox.internal".into()] })
        );
        assert_eq!(
            ssh(&["ssh", "-oHostName=10.0.0.5", "prod"]),
            Some(Remote { target: "prod".into(), resolved: vec!["10.0.0.5".into()] })
        );
        assert_eq!(
            ssh(&["ssh", "-o", "HostName devbox.internal", "prod"]),
            Some(Remote { target: "prod".into(), resolved: vec!["devbox.internal".into()] })
        );
    }

    #[test]
    fn skips_non_interactive_ssh_invocations() {
        let ssh = |xs: &[&str]| parse_ssh(&args(xs), None, None);
        for cmd in [
            &["ssh"][..],
            &["ssh", "-V"],
            &["ssh", "-G", "devbox"],
            &["ssh", "-Q", "cipher"],
            &["ssh", "-O", "exit", "devbox"],
            &["ssh", "-N", "-L", "8080:localhost:8080", "devbox"],
            &["ssh", "-n", "devbox"],
            &["ssh", "-f", "devbox", "sleep", "60"],
            &["ssh", "-T", "devbox"],
            &["ssh", "-W", "[devbox]:22", "bastion"],
            &["ssh", "-s", "devbox", "sftp"],
            &["ssh", "-o", "RequestTTY=no", "devbox"],
            &["ssh", "-o", "SessionType=none", "devbox"],
            &["ssh", "-o", "StdinNull=yes", "devbox"],
            &["ssh", "git@github.com", "git-upload-pack", "'hackclub/kairos.git'"],
            &["ssh", "devbox", "ls", "-la"],
        ] {
            assert_eq!(ssh(cmd), None, "{cmd:?}");
        }
    }

    #[test]
    fn parses_mosh_client_arguments() {
        let mosh = |xs: &[&str]| parse_mosh(&args(xs), None, None);
        assert_eq!(
            mosh(&["mosh-client", "-# ada@devbox |", "62.238.122.54", "60001"]),
            Some(Remote { target: "devbox".into(), resolved: vec!["62.238.122.54".into()] })
        );
        assert_eq!(
            mosh(&["mosh-client", "-# --ssh=ssh -p 2222 -i /key ada@prod -- tmux attach |", "62.238.122.54", "60001"]),
            Some(Remote { target: "prod".into(), resolved: vec!["62.238.122.54".into()] })
        );
        assert_eq!(
            mosh(&["mosh-client", "-# -o -p 60005 devbox |", "10.0.0.5", "60005"]),
            Some(Remote { target: "devbox".into(), resolved: vec!["10.0.0.5".into()] })
        );
        assert_eq!(
            mosh(&["mosh-client", "-# --ssh=ssh -o ProxyJump=bastion devbox |", "10.0.0.5", "60001"]),
            Some(Remote { target: "devbox".into(), resolved: vec!["10.0.0.5".into()] })
        );
        assert_eq!(
            mosh(&["mosh-client", "62.238.122.54", "60001"]),
            Some(Remote { target: "62.238.122.54".into(), resolved: vec![] })
        );
        assert_eq!(
            mosh(&["mosh-client ada@devbox |", "62.238.122.54", "60001"]),
            Some(Remote { target: "devbox".into(), resolved: vec!["62.238.122.54".into()] })
        );
    }

    #[test]
    fn resolves_ssh_config_aliases_wildcards_and_includes() {
        let dir = std::env::temp_dir().join(format!("kairos-sshcfg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".ssh/conf.d")).unwrap();
        let cfg = dir.join(".ssh/config");
        fs::write(
            dir.join(".ssh/conf.d/prod.conf"),
            "Host prod\n  HostName devbox.example.com\n  RequestTTY yes\n",
        )
        .unwrap();
        fs::write(
            &cfg,
            "# comment\nInclude conf.d/*.conf\n\nHost *.lab !skip.lab\n  HostName %h.internal\n\nHost silent\n  RequestTTY no\n\nHost *\n  HostName fallback.example.com\n",
        )
        .unwrap();

        let ssh = |xs: &[&str]| parse_ssh(&args(xs), Some(&cfg), Some(&dir));
        assert_eq!(
            ssh(&["ssh", "prod", "tmux", "attach"]),
            Some(Remote { target: "prod".into(), resolved: vec!["devbox.example.com".into()] })
        );
        assert_eq!(
            ssh(&["ssh", "gpu.lab"]),
            Some(Remote { target: "gpu.lab".into(), resolved: vec!["gpu.lab.internal".into()] })
        );
        assert_eq!(
            ssh(&["ssh", "skip.lab"]),
            Some(Remote { target: "skip.lab".into(), resolved: vec!["fallback.example.com".into()] })
        );
        assert_eq!(ssh(&["ssh", "silent"]), None);
        assert_eq!(ssh(&["ssh", "-F", "none", "prod"]), Some(Remote { target: "prod".into(), resolved: vec![] }));
        assert_eq!(
            parse_mosh(&args(&["mosh-client", "-# prod |", "62.238.122.54", "60001"]), Some(&cfg), Some(&dir)),
            Some(Remote { target: "prod".into(), resolved: vec!["devbox.example.com".into(), "62.238.122.54".into()] })
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn proxy_jump_picks_the_destination_not_the_bastion() {
        let f = Fake::new(&[(10, 1, "kitty"), (11, 10, "zsh"), (12, 11, "ssh"), (13, 12, "ssh")])
            .args(12, &["ssh", "-J", "bastion", "devbox"])
            .args(13, &["ssh", "-W", "[devbox]:22", "bastion"]);
        let desc = f.tree().descendants(10);
        assert_eq!(
            in_terminal_with(&f, &desc, None, None),
            Some(TerminalRemote::Interactive(Remote { target: "devbox".into(), resolved: vec![] }))
        );
    }

    #[test]
    fn non_interactive_ssh_is_marked_only_when_deepest() {
        let tunnel = Fake::new(&[(10, 1, "kitty"), (11, 10, "zsh"), (12, 11, "ssh")])
            .args(12, &["ssh", "-N", "-L", "8080:localhost:8080", "devbox"]);
        assert_eq!(in_terminal_with(&tunnel, &tunnel.tree().descendants(10), None, None), Some(TerminalRemote::NonInteractive));

        let background = Fake::new(&[(10, 1, "kitty"), (11, 10, "zsh"), (12, 11, "ssh"), (13, 11, "vim")])
            .args(12, &["ssh", "-N", "-L", "8080:localhost:8080", "devbox"]);
        assert_eq!(in_terminal_with(&background, &background.tree().descendants(10), None, None), None);
    }

    #[test]
    fn matches_peers_exactly_or_by_unique_short_hostname() {
        let peers = vec![
            Peer { id: 1, name: "devbox".into(), host: Some("devbox".into()) },
            Peer { id: 2, name: "prod".into(), host: Some("hetzner-hel1".into()) },
            Peer { id: 3, name: "web.staging".into(), host: None },
            Peer { id: 4, name: "web.prod".into(), host: None },
        ];
        let r = |t: &str, res: &[&str]| Remote { target: t.into(), resolved: res.iter().map(|s| (*s).into()).collect() };

        assert_eq!(match_peer(&r("devbox", &[]), &peers), Some(1));
        assert_eq!(match_peer(&r("devbox.tail1234.ts.net", &[]), &peers), Some(1));
        assert_eq!(match_peer(&r("alias", &["devbox.example.com"]), &peers), Some(1));
        assert_eq!(match_peer(&r("prod", &["62.238.122.54"]), &peers), Some(2));
        assert_eq!(match_peer(&r("hetzner-hel1.internal", &[]), &peers), Some(2));
        assert_eq!(match_peer(&r("web.prod", &[]), &peers), Some(4));
        assert_eq!(match_peer(&r("web", &[]), &peers), None, "ambiguous short label");
        assert_eq!(match_peer(&r("github.com", &[]), &peers), None);
        assert_eq!(match_peer(&r("localhost", &[]), &peers), None);
        assert_eq!(match_peer(&r("127.0.0.1", &[]), &peers), None);

        let ip_peers = vec![Peer { id: 10, name: "10.0.0.5".into(), host: None }];
        assert_eq!(match_peer(&r("10.0.0.5", &[]), &ip_peers), Some(10));
        assert_eq!(match_peer(&r("10.0.0.9", &[]), &ip_peers), None, "IPs never match by first octet");

        let dup = vec![
            Peer { id: 20, name: "ubuntu".into(), host: None },
            Peer { id: 21, name: "ubuntu".into(), host: None },
        ];
        assert_eq!(match_peer(&r("ubuntu", &[]), &dup), None, "duplicate names never guess");
    }
}
