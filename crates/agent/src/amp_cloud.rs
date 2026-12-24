//! Prompts sent to Amp's cloud threads from ampcode.com or a phone, read with the person's own `amp`, which has their
//! sign-in. See `kairos_core::sources::amp_cloud`.

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use kairos_core::event::Event;
use kairos_core::exclude::Exclusions;
use kairos_core::project::project_of;
use kairos_core::sources::amp_cloud::{listed, thread as read, Taken, Thread};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::diag::diag;
use crate::exclusions::Excluded;
use crate::status::Shared;
use crate::{now, shadow, Msg};

const FIRST: Duration = Duration::from_secs(60);
const EVERY: Duration = Duration::from_secs(600);
// Signed out, offline, or an `amp` that answers differently.
const AFTER_FAILURE: Duration = Duration::from_secs(3600);
const TIMEOUT: Duration = Duration::from_secs(60);
const MAX_BYTES: u64 = 64 * 1024 * 1024;
const LIST: &str = "50";
const MAX_FAILED: usize = 3;
const STATE: &str = "amp-cloud.json";

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
struct Known {
    /// When it was last sent a message, as of the last look.
    updated: f64,
    #[serde(default)]
    local: bool,
    #[serde(default)]
    running: bool,
    #[serde(default)]
    taken: Taken,
}

#[derive(Serialize, Deserialize)]
struct State {
    /// Prompts from before Kairos first looked aren't taken.
    since: f64,
    threads: HashMap<String, Known>,
}

/// The installed `amp`, once someone has signed in to it. Only whether the sign-in is there is looked at.
fn cli() -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    let share = std::env::var_os("XDG_DATA_HOME").filter(|_| cfg!(target_os = "linux")).map(PathBuf::from);
    if !share.unwrap_or_else(|| home.join(".local/share")).join("amp/secrets.json").is_file() {
        return None;
    }
    let amp = std::env::var_os("AMP_HOME").map_or_else(|| home.join(".amp"), PathBuf::from).join("bin");
    let brew = ["/opt/homebrew/bin", "/usr/local/bin", "/home/linuxbrew/.linuxbrew/bin"].map(PathBuf::from);
    std::iter::once(amp).chain(brew.into_iter().filter(|_| cfg!(unix))).map(|d| d.join(if cfg!(windows) { "amp.exe" } else { "amp" })).find(|p| p.is_file())
}

fn ask(cli: &Path, dir: &Path, args: &[&str]) -> Result<Value> {
    let mut cmd = Command::new(cli);
    cmd.args(args).env("AMP_SKIP_UPDATE_CHECK", "1").current_dir(dir);
    let mut child = shadow::start(cmd, Stdio::piped()).context("starting amp")?;
    let out = child.stdout.take().context("no output")?;
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = out.take(MAX_BYTES).read_to_end(&mut bytes);
        let _ = tx.send(bytes);
    });
    let code = shadow::finish(&mut child, TIMEOUT)?;
    ensure!(code == Some(0), "amp {} ended with {code:?}", args[..2].join(" "));
    Ok(serde_json::from_slice(&rx.recv_timeout(Duration::from_secs(5))?)?)
}

/// Whether `project` is one in a folder the person excluded, or right inside one.
fn excluded(ex: &Exclusions, project: &str) -> bool {
    ex.roots.iter().any(|root| {
        let inside = fs::read_dir(root).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.join(".git").exists());
        std::iter::once(root.clone()).chain(inside).any(|dir| project_of(&dir).is_some_and(|p| p.id == project))
    })
}

impl State {
    fn load(dir: &Path) -> State {
        let saved = fs::read_to_string(dir.join(STATE)).ok().and_then(|t| serde_json::from_str(&t).ok());
        saved.unwrap_or_else(|| State { since: now(), threads: HashMap::new() })
    }

    fn save(&self, dir: &Path) -> Result<()> {
        let tmp = dir.join(STATE).with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_string(self)?)?;
        Ok(fs::rename(&tmp, dir.join(STATE))?)
    }

    /// Asks only for threads that got a message since the last look, or whose agent still worked then. Also says how many
    /// couldn't be read, which are asked for again the next time.
    fn look(&mut self, ask: impl Fn(&[&str]) -> Result<Value>, ex: &Exclusions, now: f64) -> Result<(Vec<Event>, usize)> {
        let list = listed(&ask(&["threads", "list", "--json", "--include-archived", "--limit", LIST])?).context("not the list of threads")?;
        self.threads.retain(|id, _| list.iter().any(|t| t.id == *id));
        let (mut out, mut failed) = (Vec::new(), 0);
        for t in list {
            let known = self.threads.get(&t.id).copied().unwrap_or(Known { taken: Taken { prompt: self.since, reply: 0.0 }, ..Known::default() });
            if known.local || t.updated <= self.since || (t.updated <= known.updated && !known.running) {
                continue;
            }
            let got = ask(&["threads", "export", &t.id]).and_then(|v| read(&v, known.taken, now).context("not the export of a thread"));
            let next = match got {
                Err(e) => {
                    diag!("kairosd: could not read an Amp thread: {e:#}");
                    failed += 1;
                    if failed == MAX_FAILED {
                        break;
                    }
                    continue;
                }
                Ok(Thread::Local) => Known { updated: t.updated, local: true, ..known },
                Ok(Thread::Cloud { project, found, taken, running }) => {
                    if !project.as_deref().is_some_and(|p| excluded(ex, p)) {
                        out.extend(found.into_iter().map(|f| Event { harness: Some("amp".into()), ..Event::new(f.ts, project.clone(), f.kind) }));
                    }
                    Known { updated: t.updated, local: false, running, taken }
                }
            };
            self.threads.insert(t.id, next);
        }
        Ok((out, failed))
    }
}

pub fn spawn(dir: PathBuf, status: Shared, excluded: Arc<Excluded>, tx: Sender<Msg>) {
    let _ = thread::Builder::new().name("amp-cloud".into()).spawn(move || {
        let mut state = State::load(&dir);
        if let Err(e) = state.save(&dir) {
            return diag!("kairosd: can't keep what was read from Amp: {e:#}");
        }
        let mut wait = FIRST;
        loop {
            thread::sleep(wait);
            wait = EVERY;
            // Asked again once it's over, so what came before the pause isn't lost.
            if status.read().is_ok_and(|s| s.paused_until.is_some()) {
                continue;
            }
            let Some(cli) = cli() else { continue };
            match state.look(|args| ask(&cli, &dir, args), &excluded.current(), now()) {
                Ok((found, failed)) => {
                    if failed > 0 {
                        wait = AFTER_FAILURE;
                    }
                    for e in found {
                        let _ = tx.send(Msg::Event(e));
                    }
                    if let Err(e) = state.save(&dir) {
                        diag!("kairosd: can't keep what was read from Amp: {e:#}");
                    }
                }
                Err(e) => {
                    diag!("kairosd: could not read Amp's threads: {e:#}");
                    wait = AFTER_FAILURE;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::HashSet;

    use kairos_core::event::Kind;
    use serde_json::json;

    use super::*;

    const ISO: &str = "2026-12-24T01:36:02.204Z";
    const AT: f64 = 1798076162.204;

    fn export(id: &str, runs: &str, state: &str, url: &str) -> Value {
        let said = json!({ "role": "assistant", "state": { "type": "complete", "stopReason": "end_turn" }, "createdAt": "2026-12-24T01:36:09.000Z", "content": [{ "type": "text", "text": "ok" }] });
        let asked = json!({ "role": "user", "meta": { "sentAt": 1798076162204i64, "fromUserID": "me" }, "content": [{ "type": "text", "text": "add a score please" }] });
        json!({
            "id": id, "creatorUserID": "me", "messages": if state == "idle" { json!([asked, said]) } else { json!([asked]) },
            "env": { "initial": { "trees": [{ "repository": { "url": url } }] } },
            "meta": { "executorType": runs, "lastKnownAgentState": { "state": state } },
        })
    }

    struct Amp {
        threads: HashMap<&'static str, Value>,
        broken: HashSet<&'static str>,
        asked: RefCell<Vec<String>>,
    }

    impl Amp {
        fn new(threads: &[(&'static str, Value)]) -> Amp {
            Amp { threads: threads.iter().cloned().collect(), broken: HashSet::new(), asked: RefCell::default() }
        }

        fn ask(&self, args: &[&str]) -> Result<Value> {
            if args[1] == "list" {
                let mut ids: Vec<_> = self.threads.keys().collect();
                ids.sort();
                return Ok(ids.iter().map(|id| json!({ "id": id, "updated": ISO })).collect());
            }
            self.asked.borrow_mut().push(args[2].to_string());
            ensure!(!self.broken.contains(args[2]), "gone");
            Ok(self.threads[args[2]].clone())
        }

        fn look(&self, state: &mut State, ex: &Exclusions) -> (Vec<Event>, usize, Vec<String>) {
            let (found, failed) = state.look(|a| self.ask(a), ex, AT + 60.0).unwrap();
            (found, failed, self.asked.take())
        }
    }

    fn state(since: f64) -> State {
        State { since, threads: HashMap::new() }
    }

    #[test]
    fn a_thread_is_only_asked_for_when_it_has_something_new() {
        let url = "https://github.com/ada/game";
        let mut amp = Amp::new(&[("a", export("a", "sandbox", "idle", url)), ("b", export("b", "local-client", "idle", url)), ("c", export("c", "sandbox", "working", url))]);
        let mut st = state(AT - 10.0);
        let (found, failed, asked) = amp.look(&mut st, &Exclusions::default());
        assert_eq!((failed, asked), (0, vec!["a".into(), "b".into(), "c".into()]));
        let [p, r] = found.as_slice() else { panic!("{found:?}") };
        assert_eq!((p.ts, p.project.as_deref(), p.harness.as_deref()), (AT, Some("ada/game"), Some("amp")));
        assert!(matches!((&p.kind, &r.kind), (Kind::Prompt { words: 4, .. }, Kind::ReplyDone { reply_words: 1, .. })));
        // Saved and read back, only the one still running is asked for, and its prompt comes once its turn is over.
        st = serde_json::from_str(&serde_json::to_string(&st).unwrap()).unwrap();
        amp.threads.insert("c", export("c", "sandbox", "idle", url));
        let (found, _, asked) = amp.look(&mut st, &Exclusions::default());
        assert_eq!((found.len(), asked), (2, vec!["c".to_string()]));
        assert_eq!(amp.look(&mut st, &Exclusions::default()), (Vec::new(), 0, Vec::new()));
        assert!(amp.look(&mut state(AT + 1.0), &Exclusions::default()).2.is_empty(), "all from before Kairos looked");
    }

    #[test]
    fn one_thread_that_cannot_be_read_loses_nothing_and_many_end_the_look() {
        let cloud = |id| export(id, "sandbox", "idle", "https://github.com/ada/game");
        let mut amp = Amp::new(&[("a", json!({ "new": "shape" })), ("b", cloud("b")), ("c", cloud("c"))]);
        let mut st = state(0.0);
        let (found, failed, _) = amp.look(&mut st, &Exclusions::default());
        assert_eq!((found.len(), failed), (4, 1));
        amp.threads.insert("a", cloud("a"));
        assert_eq!(amp.look(&mut st, &Exclusions::default()).0.len(), 2, "asked for again");

        let mut amp = Amp::new(&[("a", cloud("a")), ("b", cloud("b")), ("c", cloud("c")), ("d", cloud("d"))]);
        amp.broken = ["a", "b", "c"].into();
        assert_eq!(amp.look(&mut state(0.0), &Exclusions::default()).2.len(), MAX_FAILED);
        assert!(state(0.0).look(|_| Ok(json!({ "error": "x" })), &Exclusions::default(), AT).is_err());
    }

    #[test]
    fn a_repo_the_person_excluded_is_left_out() {
        let root = std::env::temp_dir().join(format!("kairos-amp-cloud-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("game/.git")).unwrap();
        fs::write(root.join("game/.git/config"), "[remote \"origin\"]\n\turl = git@github.com:ada/game.git\n").unwrap();
        let amp = Amp::new(&[("a", export("a", "sandbox", "idle", "https://github.com/ada/game")), ("b", export("b", "sandbox", "idle", "https://github.com/ada/site"))]);
        for ex in [root.clone(), root.join("game")] {
            let (found, _, _) = amp.look(&mut state(0.0), &Exclusions { roots: vec![ex] });
            assert!(found.len() == 2 && found.iter().all(|e| e.project.as_deref() == Some("ada/site")), "{found:?}");
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn the_cli_runs_without_updating_itself_and_a_failure_says_so() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("kairos-amp-cli-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let amp = dir.join("amp");
        let script = |body: &str| {
            fs::write(&amp, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(&amp, fs::Permissions::from_mode(0o755)).unwrap();
        };
        // More than a pipe holds.
        script(r#"[ "$AMP_SKIP_UPDATE_CHECK" = 1 ] || exit 3; printf '["'; head -c 300000 /dev/zero | tr '\0' x; printf '"]'"#);
        let v = ask(&amp, &dir, &["threads", "list"]).unwrap();
        assert_eq!(v[0].as_str().unwrap().len(), 300_000);
        script("echo \"Error: Invalid or missing API key. Run 'amp login' to authenticate.\" >&2; exit 1");
        assert_eq!(ask(&amp, &dir, &["threads", "list"]).unwrap_err().to_string(), "amp threads list ended with Some(1)");
        script("echo not json");
        assert!(ask(&amp, &dir, &["threads", "list"]).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
