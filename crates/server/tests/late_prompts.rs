mod common;

use common::{day_seconds, upload, user_id, Chain, TestApp};
use kairos_core::event::{Kind, SentFrom};
use kairos_server::credit::{rebuild_user, recount_later};
use kairos_server::util::now;

#[tokio::test]
async fn a_late_prompt_adds_time_only_while_it_is_approved() {
    let app = TestApp::new().await;
    let mut b = app.browser();
    b.sign_in("Ada Lovelace", "ada@example.com").await;
    let uid = user_id(&app, "ada").await;
    let laptop = b.pair("laptop").await;
    // A month back, further than an upload may reach.
    let t = now() - 30.0 * 86_400.0;
    let mut chain = Chain::default();
    chain.push_from(t, Some("ada/ship"), "claude-code", Kind::ReplyDone { session: "s1".into(), reply_words: 400, tools: 0, files_changed: 0, model: None, wrote: Vec::new() });
    let prompt = Kind::Prompt { words: 80, pasted: false, model: None, session: "s1".into(), shape: None, version: None, via: None, permissions: None, text_hash: None, sent: None, sent_from: None };
    chain.push_from(t + 1000.0, Some("ada/ship"), "claude-code", prompt);
    let late = |at: f64, session: &str| Kind::LatePrompt { at, session: session.into(), words: 80, pasted: false, sent: None, sent_from: SentFrom::Phone, reply_at: None, reply_words: None, done_at: None, done_words: None };
    chain.push_from(now() - 5.0, Some("ada/ship"), "claude-code", late(t + 1000.0, "s1"));
    chain.push_from(now() - 5.0, Some("ada/ship"), "claude-code", late(t + 9000.0, "s2"));
    assert_eq!(upload(&app, &laptop, chain.take()).await.status, 200);
    let secs = |days: Vec<(String, String, String, f64)>| days.iter().filter(|d| d.2 == "remote").map(|d| d.3).sum::<f64>();
    let before = day_seconds(&app, uid).await;
    assert_eq!((recount_later(&app.st).await.unwrap(), secs(before.clone())), (0, 0.0));

    app.exec("INSERT INTO late_prompts (device_id, seq, approved) VALUES ((SELECT id FROM devices), 3, true), ((SELECT id FROM devices), 4, false)").await;
    assert_eq!(recount_later(&app.st).await.unwrap(), 1);
    let one = secs(day_seconds(&app, uid).await);
    assert!(one > 60.0, "{one}");
    assert_eq!(recount_later(&app.st).await.unwrap(), 0, "counted once");
    rebuild_user(&app.st.pool, uid).await.unwrap();
    assert_eq!(secs(day_seconds(&app, uid).await), one);

    app.exec("UPDATE late_prompts SET approved = true, counted = false WHERE seq = 4").await;
    assert_eq!(recount_later(&app.st).await.unwrap(), 1);
    assert!(secs(day_seconds(&app, uid).await) > one, "one that was never recorded");

    app.exec("UPDATE late_prompts SET approved = false, counted = false").await;
    assert_eq!(recount_later(&app.st).await.unwrap(), 1);
    assert_eq!(day_seconds(&app, uid).await, before, "and back");
    app.finish().await;
}
