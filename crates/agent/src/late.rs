use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use kairos_core::credit::LATE_SAME_SECS;
use kairos_core::event::{log_files, Event, Kind};
use kairos_core::exclude::Exclusions;
use kairos_core::paths;
use kairos_core::sources::t3code::{self, FromApp};
use kairos_core::sources::{self, Source};

use crate::diag::diag;
use crate::exclusions::Excluded;
use crate::log::first_ran;
use crate::logs::{event_of, Lookups};
use crate::update::quiet;
use crate::{now, Msg};

const AFTER: Duration = Duration::from_secs(600);
const BETWEEN: Duration = Duration::from_millis(50);
// Up to 12 GB of one log, and never without end while an agent keeps writing.
const POLLS: usize = 200;
pub const ARG: &str = "--late-prompts";
const DONE: &str = "late-prompts-done";

/// What this device already recorded.
#[derive(Default)]
struct Logged {
    first: Option<f64>,
    // Each session's prompts and whether where they were sent from is known.
    prompts: HashMap<String, Vec<(f64, bool)>>,
    paused: Vec<(f64, f64)>,
}

impl Logged {
    fn read(dir: &Path) -> Logged {
        let mut out = Logged { first: first_ran(dir), ..Logged::default() };
        for path in log_files(dir) {
            let Ok(f) = fs::File::open(path) else { continue };
            // Bytes, as a damaged line can be anything.
            for line in BufReader::new(f).split(b'\n').map_while(Result::ok) {
                let Ok(e) = serde_json::from_slice::<Event>(&line) else { continue };
                match e.kind {
                    Kind::Prompt { session, sent_from, .. } => out.prompts.entry(session).or_default().push((e.ts, sent_from.is_some())),
                    Kind::LatePrompt { session, at, .. } => out.prompts.entry(session).or_default().push((at, true)),
                    Kind::Pause { until } => out.paused.push((e.ts, until)),
                    Kind::Resume {} => {
                        for p in &mut out.paused {
                            p.1 = p.1.min(e.ts);
                        }
                    }
                    _ => {}
                }
            }
        }
        out
    }

    /// When the pause that covers `at` began.
    fn paused(&self, at: f64) -> Option<f64> {
        self.paused.iter().find(|p| p.0 <= at && at < p.1).map(|p| p.0)
    }

    fn settled(&self, session: &str, at: f64) -> bool {
        self.prompts.get(session).is_some_and(|p| p.iter().any(|(ts, known)| *known && (ts - at).abs() < LATE_SAME_SECS))
    }
}

fn scan(logged: &Logged, srcs: Vec<Box<dyn Source>>, t3: &mut FromApp, until: f64, ex: &Exclusions) -> Vec<Event> {
    let Some(first) = logged.first else { return Vec::new() };
    let mut out: Vec<Event> = Vec::new();
    t3.read_all();
    let mut projects = Lookups::new();
    // Nobody listens: a project last worked in weeks ago needs no watching.
    let (watch, _) = mpsc::channel();
    for mut s in srcs {
        s.start_at(first);
        let mut replies: HashMap<String, (f64, usize)> = HashMap::new();
        // The last prompt found in each session, by its place in `out`, until its turn ends.
        let mut open: HashMap<String, usize> = HashMap::new();
        for _ in 0..POLLS {
            let found = s.poll();
            // A big log is read in parts, and one can hold nothing to report.
            if found.is_empty() && s.health().read == 0 {
                break;
            }
            for mut f in found {
                let thread = f.kind.session().and_then(|id| s.t3_thread(id));
                t3.note(f.ts, &mut f.kind, thread.as_deref());
                match &f.kind {
                    Kind::ReplyDone { session, reply_words, .. } => {
                        // Nothing said during a pause is sent, only that the turn was over.
                        let (at, words) = logged.paused(f.ts).map_or((f.ts, *reply_words), |from| (from, 0));
                        if let Some(i) = open.remove(session) {
                            if let Kind::LatePrompt { done_at, done_words, .. } = &mut out[i].kind {
                                (*done_at, *done_words) = (Some(at), Some(words));
                            }
                        }
                        if at == f.ts {
                            replies.insert(session.clone(), (at, words));
                        }
                        continue;
                    }
                    Kind::Prompt { session, .. } => {
                        open.remove(session);
                    }
                    _ => continue,
                }
                let (at, harness) = (f.ts, s.harness_of(&f));
                let reply = f.kind.session().and_then(|id| replies.remove(id));
                if at < first || at >= until || logged.paused(at).is_some() {
                    continue;
                }
                if !matches!(&f.kind, Kind::Prompt { session, sent_from: Some(_), .. } if !logged.settled(session, at)) {
                    continue;
                }
                let Some(e) = event_of(f, harness, ex, &mut projects, &watch) else { continue };
                let Kind::Prompt { session, words, pasted, sent, sent_from: Some(sent_from), .. } = e.kind else { continue };
                let (reply_at, reply_words) = reply.unzip();
                open.insert(session.clone(), out.len());
                let kind = Kind::LatePrompt { at, session, words, pasted, sent, sent_from, reply_at, reply_words, done_at: None, done_words: None };
                let late = Event::new(now(), e.project, kind);
                out.push(Event { harness: e.harness, ..late });
            }
            thread::sleep(BETWEEN);
        }
    }
    out
}

/// Looks once through the agents' logs, back to when Kairos was installed, for prompts sent from another device that an
/// older kairosd missed. In a process of its own, as months of logs leave it with far more memory than kairosd may keep.
pub fn spawn(dir: PathBuf, tx: Sender<Msg>) {
    let done = dir.join(DONE);
    if done.exists() {
        return;
    }
    let until = now();
    let _ = thread::Builder::new().name("late-prompts".into()).spawn(move || {
        thread::sleep(AFTER);
        let late = match searched(until) {
            Ok(late) => late,
            Err(e) => return diag!("kairosd: could not search the logs for earlier prompts: {e:#}"),
        };
        diag!("kairosd: found {} earlier prompts sent from another device", late.len());
        // Done once a search finds nothing left to send, so what was lost on the way is found again at the next start.
        if late.is_empty() {
            if let Err(e) = fs::write(&done, "") {
                diag!("kairosd: could not note that the logs were searched: {e}");
            }
        }
        for e in late {
            let _ = tx.send(Msg::Event(e));
        }
    });
}

fn searched(until: f64) -> Result<Vec<Event>> {
    let out = quiet(Command::new(std::env::current_exe()?).args([ARG, &until.to_string()])).stdout(Stdio::piped()).output()?;
    ensure!(out.status.success(), "{}", out.status);
    out.stdout.split(|b| *b == b'\n').filter(|l| !l.is_empty()).map(|l| Ok(serde_json::from_slice(l)?)).collect()
}

/// `kairosd --late-prompts <until>`: prints what `spawn` sends, one event a line.
pub fn print() -> Result<()> {
    let until: f64 = std::env::args().nth(2).context("no time given")?.parse()?;
    let dir = paths::data_dir();
    kairos_core::project::load_editor_folders(dir.join(kairos_core::project::EDITOR_FOLDERS_FILE));
    let excluded = Excluded::new(dir.clone()).current();
    let mut out = String::new();
    for e in scan(&Logged::read(&dir), sources::all(), &mut FromApp::new(t3code::default_dbs()), until, &excluded) {
        out += &serde_json::to_string(&e)?;
        out.push('\n');
    }
    std::io::stdout().write_all(out.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use kairos_core::event::SentFrom;
    use kairos_core::sources::claude::Claude;

    use super::*;

    #[test]
    fn only_prompts_from_another_device_not_recorded_as_such_are_found() {
        let dir = std::env::temp_dir().join(format!("kairos-late-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (data, logs) = (dir.join("data"), dir.join("projects"));
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(logs.join("p")).unwrap();
        let time = |m: u32| chrono::DateTime::parse_from_rfc3339(&format!("2026-12-24T01:{m:02}:00Z")).unwrap().timestamp() as f64;
        let user = |m: u32, session: &str, extra: &str| {
            format!(r#"{{"type":"user","message":{{"role":"user","content":"please fix the failing parser test now"}},"timestamp":"2026-12-24T01:{m:02}:00Z","origin":{{"kind":"human"}},"promptSource":"queued"{extra},"entrypoint":"cli","cwd":"/w/p","sessionId":"{session}"}}"#)
        };
        let done = |m: u32| {
            format!(r#"{{"type":"assistant","timestamp":"2026-12-24T01:{m:02}:00Z","message":{{"model":"claude-opus-5-6","stop_reason":"end_turn","content":[{{"type":"text","text":"Fixed it in a.rs."}}]}}}}"#)
        };
        let away = r#","queueSkipSlashCommands":true"#;
        let write = |name: &str, lines: &[String]| fs::write(logs.join("p").join(name), lines.join("\n") + "\n").unwrap();
        write("s1.jsonl", &[user(1, "s1", away), done(3), user(10, "s1", ""), done(12), user(20, "s1", away), done(22), user(30, "s1", away), done(31), user(40, "s1", away), done(41), user(43, "s1", away), done(47)]);
        write("s2.jsonl", &[user(25, "s2", away), done(26), user(55, "s2", away)]);

        let recorded = |ts: f64, sent_from: Option<SentFrom>| {
            let kind = Kind::Prompt { words: 7, pasted: false, model: None, session: "s1".into(), shape: None, version: None, via: None, permissions: None, text_hash: None, sent: None, sent_from };
            serde_json::to_string(&Event::new(ts, Some("o/r".into()), kind)).unwrap()
        };
        let events = [recorded(time(5), None), recorded(time(20), None), "not json".into(), recorded(time(30), Some(SentFrom::Other)),
            serde_json::to_string(&Event::new(time(39), None, Kind::Pause { until: time(59) })).unwrap(), serde_json::to_string(&Event::new(time(41), None, Kind::Pause { until: time(58) })).unwrap(),
            serde_json::to_string(&Event::new(time(42), None, Kind::Resume {})).unwrap(),
            serde_json::to_string(&Event::new(time(45), None, Kind::Pause { until: time(49) })).unwrap(),
            // An older kairosd sent this one from a chat copied here.
            recorded(time(0), None)];
        fs::write(data.join("events-2026-12-24.jsonl"), events.join("\n") + "\n").unwrap();

        let find = || {
            let mut t3 = FromApp::new(Vec::new());
            scan(&Logged::read(&data), vec![Box::new(Claude::without_t3(vec![logs.clone()]))], &mut t3, time(50), &Exclusions::default())
        };
        let mut late = find();
        let at = |e: &Event| if let Kind::LatePrompt { at, .. } = e.kind { at } else { 0.0 };
        late.sort_by(|a, b| at(a).total_cmp(&at(b)));
        let got: Vec<_> = late
            .iter()
            .map(|e| match &e.kind {
                Kind::LatePrompt { at, session, words, reply_at, reply_words, done_at, done_words, .. } => (*at, session.as_str(), *words, reply_at.zip(*reply_words), done_at.zip(*done_words)),
                k => panic!("{k:?}"),
            })
            .collect();
        // Before Kairos was here, typed at the computer, recorded with where it came from, during a pause, and after the search
        // began: none of these.
        let want = [
            (time(20), "s1", 7, Some((time(12), 4)), Some((time(22), 4))),
            (time(25), "s2", 7, None, Some((time(26), 4))),
            (time(43), "s1", 7, None, Some((time(45), 0))),
        ];
        assert_eq!(got, want);

        let mut text = fs::read_to_string(data.join("events-2026-12-24.jsonl")).unwrap();
        late.iter().for_each(|e| text.push_str(&(serde_json::to_string(e).unwrap() + "\n")));
        fs::write(data.join("events-2026-12-24.jsonl"), text).unwrap();
        assert!(find().is_empty(), "sent once");
        fs::remove_dir_all(&dir).unwrap();
    }
}
