use std::fs;

use kairos_core::event::{verify_chain, Event, Kind, GENESIS};
use kairos_core::secret::{digest, hash_with, load, session_key};
use kairos_core::sources::claude::Claude;
use kairos_core::sources::Source;
use serde_json::json;

// Its own test binary: the secret, once loaded, stays for the whole process.
#[test]
fn a_prompt_carries_a_hash_its_session_key_checks() {
    let base = std::env::temp_dir().join(format!("kairos-prompt-hash-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let data = base.join("data");
    load(&data).unwrap();
    let secret: [u8; 32] = fs::read(data.join("prompts.key")).unwrap().try_into().unwrap();

    let projects = base.join("projects");
    fs::create_dir_all(projects.join("-w-p")).unwrap();
    let line = r#"{"type":"user","sessionId":"s1","cwd":"/w/p","timestamp":"2026-11-19T10:00:00Z","message":{"role":"user","content":"please fix the failing parser test now"}}"#;
    fs::write(projects.join("-w-p/s1.jsonl"), format!("{line}\n")).unwrap();
    let mut src = Claude::new(vec![projects]);
    src.restore(&json!({ "since": 0, "cursor": 0 }));
    let found = src.poll();
    let Some(Kind::Prompt { session, text_hash, .. }) = found.first().map(|f| &f.kind) else { panic!("{found:?}") };
    let key = session_key(&secret, session);
    assert_eq!(text_hash.as_deref(), Some(hash_with(&key, &digest("please fix the failing parser test now")).as_str()));
    assert_ne!(text_hash.as_deref(), Some(hash_with(&session_key(&secret, "s2"), &digest("please fix the failing parser test now")).as_str()));

    let mut e = Event::new(found[0].ts, Some("w/p".into()), found[0].kind.clone());
    e.seal(GENESIS);
    let sealed = serde_json::to_string(&e).unwrap();
    assert!(verify_chain(std::iter::once(sealed.as_str()), Some(GENESIS)).is_ok());
    let back: Event = serde_json::from_str(&sealed).unwrap();
    assert_eq!((back.kind, back.hash), (e.kind, e.hash));
    let _ = fs::remove_dir_all(&base);
}
