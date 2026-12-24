use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use kairos_core::sources::{self, t3code, t3code::FromApp};
use serde_json::{json, Value};

// The lab keeps what a harness wrote in a scripted session (`store.tar.gz`) and what a released kairosd reported while
// it ran (`events.jsonl`): `samples` has old versions of some, `saved` every run of a nightly (`lab/ci/samples.sh`
// fetches them). The readers here have to get the same facts out of the same files.
fn samples() -> Vec<PathBuf> {
    if let Some(dir) = std::env::var_os("KAIROS_LAB_SAMPLES") {
        let dir = PathBuf::from(dir);
        assert!(dir.is_dir(), "KAIROS_LAB_SAMPLES is set but {} is not a folder", dir.display());
        return vec![dir];
    }
    let lab = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../lab");
    ["samples", "saved"].iter().map(|d| lab.join(d)).filter(|d| d.is_dir()).collect()
}

fn folders(dir: &Path) -> Vec<PathBuf> {
    let mut all: Vec<PathBuf> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).filter(|p| p.is_dir()).collect();
    all.sort();
    all
}

const NEWER: &[&str] = &["permissions", "sent"];
// What the daemon had from outside the saved files, or read before the harness had written all of it.
const LIVE: &[(&str, &str)] = &[("antigravity", "via"), ("antigravity", "version"), ("freebuff", "version"), ("fx", "version")];

fn ms(ts: f64) -> i64 {
    (ts * 1000.0).round() as i64
}

// The daemon adds the project and the harness.
fn recorded(sample: &Path) -> Vec<(i64, Value)> {
    let text = fs::read_to_string(sample.join("events.jsonl")).unwrap();
    let mut events = Vec::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let mut e: Value = serde_json::from_str(line).unwrap();
        let fields = e.as_object_mut().unwrap();
        if fields.remove("harness").is_none_or(|h| h.is_null()) {
            continue;
        }
        let ts = fields.remove("ts").and_then(|t| t.as_f64()).unwrap();
        for added in ["project", "v", "prev", "hash", "seq", "text_hash"] {
            fields.remove(added);
        }
        events.push((ms(ts), e));
    }
    events.sort_by_key(|(ts, _)| *ts);
    events
}

/// Reads the home the way kairosd does, with every reader, as if nothing in it was read before.
fn read(home: &Path, harness: &str) -> Vec<(i64, Value)> {
    std::env::set_var("HOME", home);
    let mut t3 = FromApp::new(t3code::default_dbs());
    let mut found = Vec::new();
    for mut src in sources::all() {
        src.restore(&json!({ "since": 0, "cursor": 0 }));
        for mut f in src.poll() {
            let thread = f.kind.session().and_then(|id| src.t3_thread(id));
            t3.note(f.ts, &mut f.kind, thread.as_deref());
            if src.harness_of(&f) == harness {
                found.push((ms(f.ts), serde_json::to_value(&f.kind).unwrap()));
            }
        }
    }
    found.sort_by_key(|(ts, _)| *ts);
    found
}

#[test]
fn readers_report_what_the_released_daemon_did_for_every_saved_session() {
    let dirs = samples();
    if dirs.is_empty() {
        eprintln!("no lab/samples here, nothing checked");
        return;
    }
    let scratch = Path::new(env!("CARGO_TARGET_TMPDIR")).join("lab-samples");
    let _ = fs::remove_dir_all(&scratch);
    let (mut checked, mut wrong) = (0, Vec::new());
    for sample in dirs.iter().flat_map(|d| folders(d)).flat_map(|h| folders(&h)).flat_map(|v| folders(&v)) {
        let run: Value = serde_json::from_str(&fs::read_to_string(sample.join("run.json")).unwrap()).unwrap();
        let harness = run["harness"].as_str().unwrap();
        let name = sample.strip_prefix(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../lab")).unwrap_or(&sample).display().to_string();
        let out = scratch.join(checked.to_string());
        fs::create_dir_all(&out).unwrap();
        let tar = Command::new("tar").arg("-xzf").arg(sample.join("store.tar.gz")).arg("-C").arg(&out).status().unwrap();
        assert!(tar.success(), "could not unpack {name}");
        let (mut want, mut got) = (recorded(&sample), read(&out.join("store"), harness));
        for (w, g) in want.iter_mut().zip(got.iter_mut()) {
            // Antigravity's log doesn't say when a step ended, so the daemon goes by when it saw it. The end of a
            // Freebuff reply was 2 ms off when read again.
            if harness == "antigravity" || (w.0 - g.0).abs() <= 10 {
                g.0 = w.0;
            }
            let (w, g) = (w.1.as_object_mut().unwrap(), g.1.as_object_mut().unwrap());
            // A field newer than the daemon that recorded the sample is checked once a sample is recorded with it.
            g.retain(|field, _| w.contains_key(field) || !NEWER.contains(&field.as_str()));
            // Some readers know the model only from a reply, so the first prompt after the lab restarts the daemon has none.
            if !w.contains_key("model") {
                g.remove("model");
            }
            for (_, field) in LIVE.iter().filter(|(h, _)| *h == harness) {
                if w.contains_key(*field) != g.contains_key(*field) {
                    w.remove(*field);
                    g.remove(*field);
                }
            }
            // The daemon names a file from its project's root.
            if let (Some(rel), Some(path)) = (w.get("path").and_then(Value::as_str), g.get_mut("path")) {
                if path.as_str().is_some_and(|p| p.replace('\\', "/").ends_with(&format!("/{rel}"))) {
                    *path = json!(rel);
                }
            }
        }
        checked += 1;
        if want.is_empty() {
            wrong.push(format!("{name}: the sample has no harness events"));
        }
        for i in 0..want.len().max(got.len()) {
            if want.get(i) != got.get(i) {
                let show = |e: Option<&(i64, Value)>| e.map_or("nothing".to_string(), |(ts, kind)| format!("{ts} {kind}"));
                wrong.push(format!("{name}: event {i}\n  recorded {}\n  read     {}", show(want.get(i)), show(got.get(i))));
                break;
            }
        }
    }
    let _ = fs::remove_dir_all(&scratch);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert!(checked > 0, "{dirs:?} has no samples");
    eprintln!("{checked} sessions checked");
}
