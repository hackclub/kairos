//! `kairos remote add HOST` and `kairos remote remove NAME`: the machines in remotes.json (see `kairos_core::remote`).

use std::fs;
use std::io::{BufRead, Write};
use std::process::Stdio;

use anyhow::{bail, Result};
use kairos_core::remote::{endpoint, load, login, mount, save, Remote};

use crate::install;

const USAGE: &str = "usage: kairos remote add HOST... | kairos remote remove NAME...";
// What it prints before this is the login's own.
const START: &str = "kairos-start";

/// A host name that's safe in file names and on ssh's command line.
fn plain_host(h: &str) -> bool {
    h.starts_with(|c: char| c.is_ascii_alphanumeric()) && h.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-@".contains(&b))
}

fn yes(question: &str) -> bool {
    print!("{question} [Y/n] ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
    !line.trim().to_ascii_lowercase().starts_with('n')
}

pub fn command(args: &[String]) -> Result<()> {
    match args.split_first() {
        Some((verb, hosts)) if verb == "add" && !hosts.is_empty() => add(hosts),
        Some((verb, names)) if verb == "remove" && !names.is_empty() => remove(names),
        _ => bail!(USAGE),
    }
}

/// Runs `script` on the machine and gives what it printed, or what ssh said about why it couldn't.
fn run(host: &str, script: &str) -> std::result::Result<Vec<String>, String> {
    let mut child = login(host, None).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| e.to_string())?;
    if let Some(mut to) = child.stdin.take() {
        let _ = to.write_all(format!("echo; echo {START}\n{script}").as_bytes());
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout);
    if !text.lines().any(|l| l == START) {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(text.lines().skip_while(|l| *l != START).skip(1).map(String::from).collect())
}

fn add(hosts: &[String]) -> Result<()> {
    let mut all = load();
    let mut added = false;
    for host in hosts {
        if !plain_host(host) {
            println!("{host:?} isn't a host name. Use one from your ssh config, or user@host.");
            continue;
        }
        let to = endpoint(std::slice::from_ref(host));
        if let Some(r) = all.iter().find(|r| r.name != *host && to.is_some() && endpoint(std::slice::from_ref(&r.ssh)) == to) {
            println!("{host} is already added, as {}.", r.name);
            continue;
        }
        println!("Signing in to {host}...");
        let look = "uname -s\ncd && pwd -P\nfind / -maxdepth 0 -printf 'find\\n' 2>/dev/null || echo\npgrep -u \"$(id -u)\" -x kairosd >/dev/null && echo kairosd\n";
        let said = match run(host, look) {
            Ok(said) => said,
            Err(why) => {
                println!("{why}\nKairos needs an ssh key that signs in to {host} without asking you anything.");
                continue;
            }
        };
        let [os, home, find, running @ ..] = &said[..] else { bail!("{host} gave no answer") };
        if os != "Linux" {
            println!("Kairos works with Linux servers for now, and {host} runs {os}.");
            continue;
        }
        if find != "find" {
            println!("Kairos needs GNU find on {host}. Install the findutils package there, then run this again.");
            continue;
        }
        if running.first().is_some_and(|l| l == "kairosd")
            && yes(&format!("Kairos also runs on {host}. This device tracks your work there from now on, so stop the one on {host}?"))
            && run(host, "systemctl --user disable --now kairosd && echo stopped\n").ok().is_none_or(|said| said.is_empty())
        {
            println!("Couldn't stop it. Run this on {host}: systemctl --user disable --now kairosd");
        }
        all.retain(|r| r.name != *host);
        all.push(Remote { name: host.clone(), ssh: host.clone(), home: home.clone(), mount: mount(host) });
        added = true;
        println!("Done. Kairos now tracks your ssh and mosh sessions on {host}.");
    }
    if added {
        save(&all)?;
        restart_daemon();
    }
    Ok(())
}

fn remove(names: &[String]) -> Result<()> {
    let (gone, left): (Vec<_>, Vec<_>) = load().into_iter().partition(|r| names.contains(&r.name));
    for n in names.iter().filter(|n| !gone.iter().any(|r| r.name == **n)) {
        println!("{n} isn't one of your servers.");
    }
    if gone.is_empty() {
        return Ok(());
    }
    save(&left)?;
    // Until then it still writes to the copy.
    restart_daemon();
    for r in gone {
        if r.mount.exists() {
            fs::remove_dir_all(&r.mount)?;
        }
        println!("Removed {} and the copy of its logs.", r.name);
    }
    Ok(())
}

fn restart_daemon() {
    if let (Some(pid), Ok(dir)) = (install::daemon_pid(), install::install_dir()) {
        let _ = install::restart(&dir.join(install::exe("kairosd")), pid);
    }
}

/// For `kairos doctor`: whether each machine lets Kairos in.
pub fn describe() -> Vec<String> {
    load()
        .iter()
        .map(|r| match run(&r.ssh, "") {
            Ok(_) => format!("{} (signs in)", r.name),
            Err(why) => format!("{} (can't sign in: {why})", r.name),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_host_names_reach_ssh_and_the_data_folder() {
        for h in ["-oProxyCommand=x", "a b", "..", ".", "", "a/b", "@x"] {
            assert!(!plain_host(h), "{h}");
        }
        assert!(plain_host("ada@box.lan") && plain_host("10.0.0.2"));
    }
}
