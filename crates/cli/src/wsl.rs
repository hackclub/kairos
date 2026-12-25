//! VS Code connected to WSL (`kairos_core::wsl_editor`): what its forwarder runs on this side, and taking it all out again.

use std::io::{Read, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{bail, Result};
use kairos_core::paths::{self, API_PORT};
use kairos_core::{wakatime, wsl_editor};

/// `kairos wsl-relay on` succeeds while Kairos takes editor heartbeats, which also tells the distro that it can run
/// Windows programs (it exits with [`OFF`] once Kairos is turned off), and `kairos wsl-relay hackatime` only while it also passes them on to Hackatime. `kairos wsl-relay <method> <path> <distro> <user agent> <machine> <timezone>` hands kairosd one
/// request, its body on stdin, and prints the status and the answer. Anything that fails leaves wakatime-cli offline,
/// so it keeps the heartbeats and sends them again.
pub fn relay(args: &[String]) -> Result<ExitCode> {
    let mut body = Vec::new();
    if args.len() > 1 {
        std::io::stdin().take(16 << 20).read_to_end(&mut body)?;
    }
    let data = paths::data_dir();
    match forward(&data, API_PORT, args, body)? {
        Some(answer) => {
            std::io::stdout().write_all(answer.as_bytes())?;
            Ok(ExitCode::SUCCESS)
        }
        None => Ok(ExitCode::from(if off(&data) { OFF } else { 1 })),
    }
}

const OFF: u8 = 3;

/// Given back for good, not only while Kairos can't listen.
fn off(data: &Path) -> bool {
    wakatime::state(data).is_none() && !wakatime::parked(data)
}

/// None when Kairos doesn't hold the WakaTime config: not set up, turned off, or given back while it can't listen.
fn forward(data: &Path, port: u16, args: &[String], body: Vec<u8>) -> Result<Option<String>> {
    let Some(state) = wakatime::state(data).filter(|_| !wakatime::parked(data)) else {
        return Ok(None);
    };
    let (method, path, distro, headers) = match args {
        [on] if on == "on" => return Ok(Some(String::new())),
        [ask] if ask == "hackatime" => return Ok(wakatime::hosts(data).iter().any(|h| h == "hackatime.hackclub.com").then(String::new)),
        [method, path, distro, headers @ ..] if path.starts_with("/wakatime/v1/") => (method, path, distro, headers),
        _ => bail!("usage: kairos wsl-relay on"),
    };
    let client = reqwest::blocking::Client::builder().no_proxy().timeout(wsl_editor::PATIENCE + Duration::from_secs(5)).build()?;
    let url = format!("http://127.0.0.1:{port}{path}");
    let mut request = match method.as_str() {
        "GET" => client.get(url),
        "POST" => client.post(url).header("Content-Type", "application/json").body(body),
        _ => bail!("unknown method {method:?}"),
    };
    request = request.basic_auth(&state.key, None::<&str>).header(wsl_editor::HEADER, distro);
    for (name, value) in ["User-Agent", "X-Machine-Name", "Timezone"].into_iter().zip(headers) {
        if !value.is_empty() {
            request = request.header(name, value);
        }
    }
    let answer = request.send()?;
    let status = answer.status().as_u16();
    Ok(Some(format!("{status}\n{}", answer.text()?)))
}

/// Uninstall takes Kairos's files out of the distros that are running. Others are never started: what's there switches
/// itself off and clears itself away the next time VS Code connects.
pub fn remove_all() {
    // Nobody without WSL gets a wsl.exe run at them.
    #[cfg(windows)]
    if paths::data_dir().join(wsl_editor::TOKEN_FILE).is_file() {
        // A distro that hangs mustn't hold up the uninstall.
        let (done, wait) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            remove_from_running();
            let _ = done.send(());
        });
        let _ = wait.recv_timeout(Duration::from_secs(45));
    }
}

#[cfg(windows)]
fn remove_from_running() {
    for distro in running() {
        let root = kairos_core::sources::wsl::distro_root(&distro);
        let mut homes: Vec<String> = std::fs::read_dir(root.join("home"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().to_str().map(|n| format!("/home/{n}")))
            .collect();
        homes.push("/root".into());
        for home in homes {
            if kairos_core::sources::wsl::windows_path(&root, &home).is_some_and(|h| h.join(".kairos-wsl").is_dir()) {
                if !matches!(wsl_editor::run(&distro, &home, &wsl_editor::remove_script(), &[]), Ok(0)) {
                    println!("Could not take Kairos out of {distro}. It clears itself the next time VS Code connects there.");
                }
            }
        }
    }
}

#[cfg(windows)]
fn running() -> Vec<String> {
    let out = wsl_editor::command().args(["--list", "--running", "--quiet"]).output();
    let Ok(out) = out else { return Vec::new() };
    // An older wsl.exe writes UTF-16 whatever WSL_UTF8 says, and distro names are ASCII.
    let text = String::from_utf8_lossy(&out.stdout).replace(['\0', '\u{fffd}', '\u{feff}'], "");
    text.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect()
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::thread;

    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn a_request_reaches_kairosd_with_its_key_and_distro_only_while_kairos_holds_the_config() {
        let data = std::env::temp_dir().join(format!("kairos-wsl-relay-{}", std::process::id()));
        std::fs::create_dir_all(&data).unwrap();
        let post = args(&["POST", "/wakatime/v1/users/current/heartbeats.bulk", "Ubuntu-24.04", "wakatime/v3 vscode/1", "box", ""]);
        assert_eq!(forward(&data, 1, &args(&["on"]), Vec::new()).unwrap(), None);
        assert_eq!(forward(&data, 1, &post, b"[]".to_vec()).unwrap(), None);
        assert!(off(&data));

        let cfg = data.join(".wakatime.cfg");
        wakatime::take(&data, &cfg).unwrap();
        wakatime::park(&data).unwrap();
        assert!(!off(&data) && forward(&data, 1, &args(&["on"]), Vec::new()).unwrap().is_none(), "only while the port is taken");
        wakatime::unpark(&data).unwrap();
        assert!(!off(&data));
        assert_eq!(forward(&data, 1, &args(&["on"]), Vec::new()).unwrap(), Some(String::new()));
        assert!(forward(&data, 1, &post, b"[]".to_vec()).is_err(), "kairosd isn't listening");
        assert_eq!(forward(&data, 1, &args(&["hackatime"]), Vec::new()).unwrap(), None, "passes on to nobody");
        wakatime::connect_hackatime(&data, &cfg, "11111111-2222-4333-8444-555555555555").unwrap();
        wakatime::repoint(&data, 1.0).unwrap();
        assert_eq!(forward(&data, 1, &args(&["hackatime"]), Vec::new()).unwrap(), Some(String::new()));
        assert!(forward(&data, 1, &args(&["GET", "/v1/status", "x"]), Vec::new()).is_err());

        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let seen = thread::spawn(move || {
            let (stream, _) = server.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut head = Vec::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                head.push(line.trim().to_string());
            }
            let mut body = [0; 2];
            reader.read_exact(&mut body).unwrap();
            reader.get_mut().write_all(b"HTTP/1.1 202 Accepted\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}").unwrap();
            (head, body)
        });
        assert_eq!(forward(&data, port, &post, b"[]".to_vec()).unwrap().as_deref(), Some("202\n{}"));
        let (head, body) = seen.join().unwrap();
        assert_eq!(&body, b"[]");
        assert_eq!(head[0], "POST /wakatime/v1/users/current/heartbeats.bulk HTTP/1.1");
        let header = |name: &str| head.iter().filter_map(|l| l.split_once(": ")).find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.to_string());
        let key = wakatime::state(&data).unwrap().key;
        let basic = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, format!("{key}:"));
        assert_eq!(header("authorization"), Some(format!("Basic {basic}")));
        assert_eq!(header("x-kairos-wsl").as_deref(), Some("Ubuntu-24.04"));
        assert_eq!(header("user-agent").as_deref(), Some("wakatime/v3 vscode/1"));
        assert_eq!(header("x-machine-name").as_deref(), Some("box"));
        assert_eq!(header("timezone"), None);

        wakatime::turn_off(&data).unwrap();
        assert_eq!(forward(&data, port, &args(&["on"]), Vec::new()).unwrap(), None);
        let _ = std::fs::remove_dir_all(&data);
    }
}
