use std::collections::HashSet;
use std::path::Path;

use anyhow::{bail, Result};
use chrono::{Local, TimeZone};
use kairos_core::account::{self, DEFAULT_SERVER};
use kairos_core::labels::{on_file, read_rows, Row};
use kairos_core::paths;

const USAGE: &str = "usage: kairos labels [N]";
const SHOWN: usize = 20;
const MONTH_SECS: f64 = 30.0 * 86400.0;

pub fn command(args: &[String]) -> Result<()> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    println!("{}", run(&paths::data_dir(), args, now)?);
    Ok(())
}

fn when(ts: f64) -> String {
    Local.timestamp_opt(ts as i64, 0).single().map(|t| t.format("%b %e %H:%M").to_string()).unwrap_or_default()
}

fn run(data: &Path, args: &[String], now: f64) -> Result<String> {
    let shown = match args {
        [] => SHOWN,
        [n] => match n.parse::<usize>() {
            Ok(n) if n > 0 => n,
            _ => bail!("{USAGE}"),
        },
        _ => bail!("{USAGE}"),
    };
    // A copied session (a fork, a reopened thread) sends a prompt again with its own hash: it counts once.
    let mut seen = HashSet::new();
    let rows: Vec<Row> = read_rows(data).into_iter().filter(|r| r.ts >= now - MONTH_SECS && seen.insert((r.ts.to_bits(), r.harness.clone()))).collect();
    if !on_file(data).exists() && rows.is_empty() {
        let server = account::load(data).map_or(DEFAULT_SERVER.to_string(), |a| a.server);
        return Ok(format!(
            "Prompt labels aren't on for this device yet. Turn them on in Settings, under Experimental: {}/settings#labels. Devices pick it up within 5 minutes.",
            server.trim_end_matches('/')
        ));
    }
    if rows.is_empty() {
        return Ok("No labeled prompts yet. Your next prompts show up here.".into());
    }
    let mut out = String::from("Your latest prompts and their labels (experimental):\n\n");
    for r in &rows[rows.len().saturating_sub(shown)..] {
        let label = if r.labels.go { "go-ahead" } else if r.labels.question { "question" } else { "" };
        out.push_str(&format!("  {}  {label:<8}  {}\n", when(r.ts), r.labels.preview));
    }
    let go = rows.iter().filter(|r| r.labels.go).count();
    let questions = rows.iter().filter(|r| r.labels.question).count();
    out.push_str(&format!("\nLast 30 days: {} labeled. Questions: at least {questions}. Go-aheads: at least {go}.", rows.len()));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use kairos_core::labels::{label, ROWS_FILE};

    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kairos-cli-labels-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn row(ts: f64, text: &str) -> String {
        let r = Row { hash: format!("h{ts}"), ts, harness: None, project: None, labels: label(text).unwrap(), sent: true };
        serde_json::to_string(&r).unwrap() + "\n"
    }

    #[test]
    fn off_points_to_settings_and_on_lists_the_newest() {
        let dir = tmp("list");
        assert!(run(&dir, &[], 10.0).unwrap().starts_with("Prompt labels aren't on for this device yet."));
        fs::write(on_file(&dir), "").unwrap();
        assert!(run(&dir, &[], 10.0).unwrap().starts_with("No labeled prompts yet."));
        fs::write(dir.join(ROWS_FILE), row(1.0, "yes") + &row(2.0, "why is the build slow?") + &row(3.0, "add a dark mode")).unwrap();
        let out = run(&dir, &["2".into()], 10.0).unwrap();
        assert!(!out.contains("  yes") && out.contains("question  why is the build slow?") && out.contains("add a dark mode"));
        assert!(out.ends_with("Last 30 days: 3 labeled. Questions: at least 1. Go-aheads: at least 1."));
        assert!(run(&dir, &["0".into()], 10.0).is_err());
    }

    #[test]
    fn a_copied_prompt_counts_once_and_old_rows_not_at_all() {
        let dir = tmp("copies");
        fs::write(on_file(&dir), "").unwrap();
        let row = |hash: &str, ts: f64, text: &str| {
            let r = Row { hash: hash.into(), ts, harness: Some("claude-code".into()), project: None, labels: label(text).unwrap(), sent: true };
            serde_json::to_string(&r).unwrap() + "\n"
        };
        let rows = row("old", 1.0, "why?") + &row("a", 3_000_000.0, "why is the build slow?") + &row("copy", 3_000_000.0, "why is the build slow?") + &row("b", 3_000_001.0, "yes");
        fs::write(dir.join(ROWS_FILE), rows).unwrap();
        let out = run(&dir, &[], 3_000_100.0).unwrap();
        assert_eq!(out.matches("why is the build slow?").count(), 1, "{out}");
        assert!(out.ends_with("Last 30 days: 2 labeled. Questions: at least 1. Go-aheads: at least 1."), "{out}");
    }
}
