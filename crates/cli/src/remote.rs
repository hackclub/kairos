//! `kairos remote`: the machines in remotes.json (see `kairos_core::remote`) and whether kairosd adds more by itself.

use std::fs;
use std::io::{BufRead, Write};
use std::process::Stdio;

use anyhow::{bail, Result};
use kairos_core::remote::{endpoint, load, login, look, look_script, mount, save, Remote, Remotes};

use crate::install;

const USAGE: &str = "usage: kairos remote on | off | add HOST... | remove HOST...";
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
        Some((verb, [])) if verb == "on" => on(),
        Some((verb, [])) if verb == "off" => off(),
        Some((verb, hosts)) if verb == "add" && !hosts.is_empty() => add(hosts),
        Some((verb, names)) if verb == "remove" && !names.is_empty() => remove(names),
        _ => bail!(USAGE),
    }
}

fn on() -> Result<()> {
    let all = load().unwrap_or_default();
    if !all.on {
        save(&Remotes { on: true, ..all })?;
        restart_daemon();
    }
    println!("On. When you ssh or mosh into a server, Kairos signs in there too, and tracks it if you run an agent there.");
    println!("It uses your ssh key, so the key has to work without asking you anything.");
    Ok(())
}

fn off() -> Result<()> {
    let (skipped, gone): (Vec<_>, Vec<_>) = load().unwrap_or_default().machines.into_iter().partition(|r| r.skip);
    save(&Remotes { on: false, machines: skipped })?;
    restart_daemon();
    delete_copies(&gone)?;
    println!("Off. Kairos signs in to none of your servers, and its copies of their logs are deleted.");
    Ok(())
}

/// Runs `script` on the machine and gives what it printed, or what ssh said about why it couldn't.
fn run(ssh: &[String], script: &str) -> std::result::Result<Vec<String>, String> {
    let mut child = login(ssh, None).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| e.to_string())?;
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
    let mut all = load().unwrap_or_default();
    let mut added = false;
    for host in hosts {
        if !plain_host(host) {
            println!("{host:?} isn't a host name. Use one from your ssh config, or user@host.");
            continue;
        }
        let known = find(&all.machines, host);
        let ssh = known.map(|i| &all.machines[i]).filter(|r| r.name == *host).map_or_else(|| vec![host.clone()], |r| r.ssh.clone());
        if let Some(r) = known.map(|i| &all.machines[i]).filter(|r| !r.skip && r.name != *host) {
            println!("{host} is already added, as {}.", r.name);
            continue;
        }
        println!("Signing in to {host}...");
        let said = match run(&ssh, &look_script()) {
            Ok(said) => said,
            Err(why) => {
                println!("{why}\nKairos needs an ssh key that signs in to {host} without asking you anything.");
                continue;
            }
        };
        let there = match look(&said) {
            Ok(there) => there,
            Err(why) => {
                println!("Kairos can't track {host}: {why}.");
                continue;
            }
        };
        if dirs::home_dir().is_some_and(|h| there.same_logs(&h)) {
            println!("Kairos can't track {host}: its agents' logs are this device's own.");
            continue;
        }
        let same = all.machines.iter().position(|r| !there.id.is_empty() && r.id == there.id);
        if let Some(r) = same.filter(|_| known.is_none()).map(|i| &mut all.machines[i]).filter(|r| !r.skip) {
            println!("{host} is already added, as {}.", r.name);
            r.also.push(ssh);
            added = true;
            continue;
        }
        let known = known.or(same);
        if there.kairosd
            && yes(&format!("Kairos also runs on {host}. This device tracks your work there from now on, so stop the one on {host}?"))
            && run(&ssh, "systemctl --user disable --now kairosd && echo stopped\n").ok().is_none_or(|said| said.is_empty())
        {
            println!("Couldn't stop it. Run this on {host}: systemctl --user disable --now kairosd");
        }
        let old = known.map(|i| all.machines.remove(i)).unwrap_or_default();
        let also = old.ways().filter(|w| !w.is_empty() && **w != ssh).cloned().collect();
        all.machines.push(Remote { name: host.clone(), ssh, also, id: there.id, home: there.home, mount: mount(host), skip: false });
        added = true;
        println!("Done. Kairos now tracks your ssh and mosh sessions on {host}.");
    }
    if added {
        save(&all)?;
        restart_daemon();
    }
    Ok(())
}

/// The machine called `host`, or the one ssh goes to with it.
fn find(machines: &[Remote], host: &str) -> Option<usize> {
    machines.iter().position(|r| r.name == host).or_else(|| {
        let to = endpoint(&[host.to_string()]).filter(|_| plain_host(host))?;
        machines.iter().position(|r| r.ways().any(|w| endpoint(w).as_ref() == Some(&to)))
    })
}

fn remove(hosts: &[String]) -> Result<()> {
    let mut all = load().unwrap_or_default();
    let mut gone = Vec::new();
    let mut changed = false;
    for host in hosts {
        match find(&all.machines, host) {
            Some(i) if all.on => {
                if !all.machines[i].skip {
                    gone.push(all.machines[i].clone());
                }
                all.machines[i].skip = true;
            }
            Some(i) => gone.push(all.machines.remove(i)),
            None if all.on && plain_host(host) => {
                all.machines.push(Remote { name: host.clone(), ssh: vec![host.clone()], mount: mount(host), skip: true, ..Remote::default() });
            }
            None => {
                println!("{host} isn't one of your servers.");
                continue;
            }
        }
        changed = true;
        println!("{}", if all.on { format!("Done. Kairos leaves {host} alone. To undo it: kairos remote add {host}") } else { format!("Removed {host}.") });
    }
    if !changed {
        return Ok(());
    }
    save(&all)?;
    // Until then it still writes to the copies.
    restart_daemon();
    delete_copies(&gone)
}

fn delete_copies(of: &[Remote]) -> Result<()> {
    for r in of.iter().filter(|r| r.mount.exists()) {
        fs::remove_dir_all(&r.mount)?;
    }
    Ok(())
}

fn restart_daemon() {
    if let (Some(pid), Ok(dir)) = (install::daemon_pid(), install::install_dir()) {
        let _ = install::restart(&dir.join(install::exe("kairosd")), pid);
    }
}

/// For `kairos doctor`: whether it's on, and whether each machine lets Kairos in.
pub fn describe() -> Vec<String> {
    let Some(all) = load() else { return Vec::new() };
    let state = |r: &Remote| {
        if r.skip {
            return "left alone, you removed it".to_string();
        }
        let mut why = String::new();
        for way in r.ways() {
            match run(way, "") {
                Ok(_) => return "signs in".into(),
                Err(e) => why = e,
            }
        }
        format!("can't sign in: {why}")
    };
    let on = match all.on {
        true => "on",
        false if all.machines.iter().any(|r| !r.skip) => "only the servers you added",
        false => "off",
    };
    std::iter::once(on.to_string()).chain(all.machines.iter().map(|r| format!("{} ({})", r.name, state(r)))).collect()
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
