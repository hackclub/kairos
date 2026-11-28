//! A secret only this device knows. Each prompt carries a hash of its text under a key made from the secret and the
//! prompt's session, so the hash says nothing about the text. Showing a session's prompts later gives out only that
//! session's key, which checks them against the hashes sent at the time and opens no other session.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::OnceLock;

use anyhow::{Context, Result};

use crate::account::write_private;
use crate::parse::strip_reminders;

const FILE: &str = "prompts.key";
/// Hex digits kept of a hash, 128 bits.
const HASH_HEX: usize = 32;

static SECRET: OnceLock<[u8; 32]> = OnceLock::new();

/// Reads the device's secret from `dir`, making it the first time. prompt_hash gives None until this ran.
pub fn load(dir: &Path) -> Result<()> {
    let _ = SECRET.set(read_or_make(dir)?);
    Ok(())
}

fn read_or_make(dir: &Path) -> Result<[u8; 32]> {
    let path = dir.join(FILE);
    match fs::read(&path) {
        // A file cut short can't remake the old hashes either, so it gets a new secret.
        Ok(b) => {
            if let Ok(s) = <[u8; 32]>::try_from(b.as_slice()) {
                return Ok(s);
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    }
    let mut s = [0u8; 32];
    getrandom::fill(&mut s).map_err(|e| anyhow::anyhow!("os random: {e}"))?;
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let tmp = path.with_extension("key.tmp");
    write_private(&tmp, &s).with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, &path).with_context(|| format!("writing {}", path.display()))?;
    Ok(s)
}

/// What a prompt's hash is made from: the text the person sent, without the reminders a harness adds to it.
pub fn digest(text: &str) -> [u8; 32] {
    *blake3::hash(strip_reminders(text).trim().as_bytes()).as_bytes()
}

/// The key that checks one session's prompt hashes.
pub fn session_key(secret: &[u8; 32], session: &str) -> [u8; 32] {
    *blake3::keyed_hash(secret, session.as_bytes()).as_bytes()
}

pub fn hash_with(key: &[u8; 32], digest: &[u8; 32]) -> String {
    blake3::keyed_hash(key, digest).to_hex()[..HASH_HEX].to_string()
}

/// The prompt's hash, or None where the device's secret isn't loaded (anywhere but kairosd).
pub fn prompt_hash(session: &str, text: &str) -> Option<String> {
    digest_hash(session, &digest(text))
}

pub fn digest_hash(session: &str, digest: &[u8; 32]) -> Option<String> {
    SECRET.get().map(|s| hash_with(&session_key(s, session), digest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_key_checks_its_own_prompts_and_no_others() {
        let secret = [7u8; 32];
        let (a, b) = (session_key(&secret, "a"), session_key(&secret, "b"));
        let sent = hash_with(&a, &digest("fix the login bug"));
        assert_eq!(sent.len(), HASH_HEX);
        assert_eq!(hash_with(&a, &digest("  fix the login bug\n")), sent);
        assert_eq!(hash_with(&a, &digest("<system-reminder>x</system-reminder>fix the login bug")), sent);
        assert_ne!(hash_with(&a, &digest("fix the login bugs")), sent);
        assert_ne!(hash_with(&b, &digest("fix the login bug")), sent);
        assert_ne!(hash_with(&session_key(&[8u8; 32], "a"), &digest("fix the login bug")), sent);
    }

    #[test]
    fn the_secret_is_made_once_and_kept() {
        let dir = std::env::temp_dir().join(format!("kairos-secret-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let first = read_or_make(&dir).unwrap();
        assert_eq!(read_or_make(&dir).unwrap(), first);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(dir.join(FILE)).unwrap().permissions().mode() & 0o777, 0o600);
        }
        fs::write(dir.join(FILE), b"short").unwrap();
        let fresh = read_or_make(&dir).unwrap();
        assert_ne!(fresh, first);
        assert_eq!(read_or_make(&dir).unwrap(), fresh);
        let _ = fs::remove_dir_all(&dir);
    }
}
