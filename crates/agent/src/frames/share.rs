//! Sends the server the pictures it asks for, only ones this device has in a project the person shares. The server checks
//! each against its blake3.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use kairos_core::account::Account;
use kairos_core::event::Kind;
use reqwest::blocking::Client;
use reqwest::StatusCode;

use super::{edits, lines, DIR};

/// Every kept picture by its name, and which of them this computer's own index has in a project the person shares.
fn kept(dir: &Path, share: &[String]) -> (HashMap<String, PathBuf>, HashSet<String>) {
    let (mut kept, mut shared) = (HashMap::new(), HashSet::new());
    let Ok(days) = fs::read_dir(dir.join(DIR)) else { return (kept, shared) };
    for day in days.flatten() {
        let Ok(files) = fs::read_dir(day.path()) else { continue };
        for f in files.flatten() {
            let path = f.path();
            if let Some(name) = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".jpg")) {
                kept.insert(name.to_string(), path.clone());
            }
        }
        let index = lines(&day.path());
        let (deleted, put) = edits(&index);
        for l in &index {
            let Kind::Frame { picture: Some(picture), .. } = &l.kind else { continue };
            let project = put.get(picture.as_str()).copied().or(l.project.as_deref());
            if !deleted.contains(picture.as_str()) && project.is_some_and(|p| share.iter().any(|s| s == p)) {
                shared.insert(picture.clone());
            }
        }
    }
    (kept, shared)
}

/// Uploads what it can and tells the server which pictures are gone. Stops at the first answer that means later.
pub fn send(acct: &Account, client: &Client, dir: &Path, share: &[String], want: &[String]) -> Result<usize, String> {
    let base = format!("{}/api/v1/frames", acct.server.trim_end_matches('/'));
    let (kept, shared) = kept(dir, share);
    let mut sent = 0;
    let mut gone = Vec::new();
    for picture in want {
        let jpg = kept.get(picture).and_then(|p| fs::read(p).ok()).filter(|b| blake3::hash(b).to_hex().as_str() == picture);
        let Some(jpg) = jpg else {
            gone.push(picture.clone());
            continue;
        };
        // Moved or deleted here a moment ago, and the server hasn't heard yet.
        if !shared.contains(picture) {
            continue;
        }
        let res = client
            .post(format!("{base}/{picture}"))
            .bearer_auth(&acct.token)
            .header(reqwest::header::CONTENT_TYPE, "image/jpeg")
            .body(jpg)
            .send()
            .map_err(|e| e.to_string())?;
        match res.status() {
            s if s.is_success() => sent += 1,
            // Deleted or unshared since the server asked: nothing to send.
            StatusCode::NOT_FOUND | StatusCode::FORBIDDEN | StatusCode::CONFLICT => {}
            s => return Err(format!("server answered {s} to a picture")),
        }
    }
    if !gone.is_empty() {
        let res = client
            .post(format!("{base}/gone"))
            .bearer_auth(&acct.token)
            .json(&serde_json::json!({ "pictures": gone }))
            .send()
            .map_err(|e| e.to_string())?;
        if !res.status().is_success() {
            return Err(format!("server answered {} to gone pictures", res.status()));
        }
    }
    Ok(sent)
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::channel;
    use std::thread;

    use tiny_http::{Response, Server};

    use crate::frames::{note_in, Line};

    use super::*;

    #[test]
    fn sends_kept_pictures_and_names_the_gone_ones() {
        let dir = std::env::temp_dir().join(format!("kairos-share-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let day = dir.join(DIR).join("2026-12-16");
        fs::create_dir_all(&day).unwrap();
        let jpg = vec![0xff, 0xd8, 0xff, 1, 2, 3];
        let kept = blake3::hash(&jpg).to_hex().to_string();
        fs::write(day.join(format!("{kept}.jpg")), &jpg).unwrap();
        let frame = |picture: &str, project: Option<&str>| {
            let kind = Kind::Frame { app: "krita".into(), change: None, picture: Some(picture.into()), front: Some(30.0), pointer: None };
            note_in(&day, &Line { ts: 1.0, project: project.map(Into::into), kind }).unwrap();
        };
        frame(&kept, Some("ada/ship"));
        let extra = |n: u8| {
            let jpg = vec![0xff, 0xd8, 0xff, n];
            let name = blake3::hash(&jpg).to_hex().to_string();
            fs::write(day.join(format!("{name}.jpg")), &jpg).unwrap();
            name
        };
        let (private, nowhere, moved, unlisted) = (extra(1), extra(2), extra(3), extra(4));
        frame(&private, Some("ada/diary"));
        frame(&nowhere, None);
        frame(&moved, Some("ada/ship"));
        let kind = Kind::FrameProject { pictures: vec![moved.clone()], at: 1.0, to: "ada/diary".into() };
        note_in(&day, &Line { ts: 2.0, project: None, kind }).unwrap();
        let broken = "b".repeat(64);
        fs::write(day.join(format!("{broken}.jpg")), b"not it").unwrap();
        let missing = "a".repeat(64);

        let server = Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", server.server_addr().to_ip().unwrap().port());
        let (tx, rx) = channel();
        thread::spawn(move || {
            for mut request in server.incoming_requests() {
                let mut body = Vec::new();
                let _ = request.as_reader().read_to_end(&mut body);
                let auth = request.headers().iter().find(|h| h.field.equiv("Authorization")).map(|h| h.value.to_string());
                let _ = tx.send((request.url().to_string(), auth, body));
                let _ = request.respond(Response::empty(201));
            }
        });
        let acct = Account { server: url, token: "tok".into(), username: "ada".into() };
        let client = Client::new();
        let want = vec![missing.clone(), private, nowhere, moved, unlisted, kept.clone(), broken.clone()];
        assert_eq!(send(&acct, &client, &dir, &["ada/ship".into()], &want), Ok(1));

        let (path, auth, body) = rx.recv().unwrap();
        assert_eq!(path, format!("/api/v1/frames/{kept}"));
        assert_eq!(auth.as_deref(), Some("Bearer tok"));
        assert_eq!(body, jpg);
        let (path, _, body) = rx.recv().unwrap();
        assert_eq!(path, "/api/v1/frames/gone");
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["pictures"], serde_json::json!([missing, broken]));
        let _ = fs::remove_dir_all(&dir);
    }
}
