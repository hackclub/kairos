use std::time::Duration;

use anyhow::{bail, Context, Result};
use deadpool_postgres::{Manager, ManagerConfig, Pool, QueueMode, RecyclingMethod, Runtime};
use tokio_postgres::NoTls;

const MIGRATIONS: &[(i32, &str, &str)] = &[
    (1, "init", include_str!("../migrations/0001_init.sql")),
    (2, "tool_days", include_str!("../migrations/0002_tool_days.sql")),
    (3, "review_notes", include_str!("../migrations/0003_review_notes.sql")),
    (4, "commit_evidence", include_str!("../migrations/0004_commit_evidence.sql")),
    (5, "credit_revision", include_str!("../migrations/0005_credit_revision.sql")),
    (6, "timezone_set", include_str!("../migrations/0006_timezone_set.sql")),
    (7, "project_aliases", include_str!("../migrations/0007_project_aliases.sql")),
    (8, "departed", include_str!("../migrations/0008_departed.sql")),
    (9, "device_grants", include_str!("../migrations/0009_device_grants.sql")),
    (10, "sign_in_repeat", include_str!("../migrations/0010_sign_in_repeat.sql")),
    (11, "commit_not_before", include_str!("../migrations/0011_commit_not_before.sql")),
    (12, "tokens", include_str!("../migrations/0012_tokens.sql")),
    (13, "hide_projects", include_str!("../migrations/0013_hide_projects.sql")),
    (14, "device_networks", include_str!("../migrations/0014_device_networks.sql")),
    (15, "receipts", include_str!("../migrations/0015_receipts.sql")),
    (16, "events_by_kind", include_str!("../migrations/0016_events_by_kind.sql")),
    (17, "prompt_labels", include_str!("../migrations/0017_prompt_labels.sql")),
    (18, "hackatime_sync", include_str!("../migrations/0018_hackatime_sync.sql")),
    (19, "hackatime_flow_project", include_str!("../migrations/0019_hackatime_flow_project.sql")),
    (20, "hackatime_by_day", include_str!("../migrations/0020_hackatime_by_day.sql")),
    (21, "flags", include_str!("../migrations/0021_flags.sql")),
    (22, "hackatime_fractions", include_str!("../migrations/0022_hackatime_fractions.sql")),
    (23, "perf_indexes", include_str!("../migrations/0023_perf_indexes.sql")),
    (24, "frames", include_str!("../migrations/0024_frames.sql")),
    (25, "frame_share", include_str!("../migrations/0025_frame_share.sql")),
    (26, "recount_later", include_str!("../migrations/0026_recount_later.sql")),
    (27, "godot_addon", include_str!("../migrations/0027_godot_addon.sql")),
    (28, "ssh", include_str!("../migrations/0028_ssh.sql")),
    (29, "remote", include_str!("../migrations/0029_remote.sql")),
    (30, "device_clocks", include_str!("../migrations/0030_device_clocks.sql")),
    (31, "late_prompts", include_str!("../migrations/0031_late_prompts.sql")),
    (32, "hackatime_owner", include_str!("../migrations/0032_hackatime_owner.sql")),
    (33, "present_keys", include_str!("../migrations/0033_present_keys.sql")),
];
const MIGRATION_LOCK: i64 = 0x6b61_6972_6f73;

/// Postgres has a quarter of a CPU and 512 MiB here: compiling queries and parallel workers cost more than they save.
const SESSION: &str = "-c jit=off -c max_parallel_workers_per_gather=0";

pub fn pool(url: &str) -> Result<Pool> {
    let mut cfg: tokio_postgres::Config = url.parse().context("DATABASE_URL is not a valid Postgres URL")?;
    let options = format!("{} {SESSION}", cfg.get_options().unwrap_or_default());
    cfg.options(options.trim());
    pool_from(cfg)
}

pub fn pool_from(cfg: tokio_postgres::Config) -> Result<Pool> {
    let mgr = Manager::from_config(cfg, NoTls, ManagerConfig { recycling_method: RecyclingMethod::Fast });
    // A handler must not hold a connection while something it calls takes another: with every
    // connection held that way the pool can never hand one out. The wait timeout turns such a
    // mistake into failed requests instead of a server that hangs.
    // Last in, first out: a quiet hour runs on one or two connections and the rest go idle.
    Ok(Pool::builder(mgr)
        .max_size(16)
        .queue_mode(QueueMode::Lifo)
        .runtime(Runtime::Tokio1)
        .wait_timeout(Some(Duration::from_secs(10)))
        .build()?)
}

/// An open connection holds about 10 MB in Postgres even when nothing uses it.
pub fn close_idle(pool: &Pool, idle: Duration) {
    pool.retain(|_, m| m.last_used() < idle);
}

/// Each migration runs in its own transaction under an advisory lock, so two servers starting at once never race.
pub async fn migrate(pool: &Pool) -> Result<Vec<i32>> {
    let mut c = pool.get().await?;
    c.execute("SELECT pg_advisory_lock($1)", &[&MIGRATION_LOCK]).await?;
    let res = apply(&mut c).await;
    let unlocked = c.execute("SELECT pg_advisory_unlock($1)", &[&MIGRATION_LOCK]).await;
    let applied = res?;
    unlocked?;
    Ok(applied)
}

async fn apply(c: &mut deadpool_postgres::Client) -> Result<Vec<i32>> {
    c.batch_execute(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version INT PRIMARY KEY,
            name TEXT NOT NULL,
            applied_at TIMESTAMPTZ NOT NULL DEFAULT now()
        )",
    )
    .await?;
    let newest: Option<i32> = c.query_one("SELECT max(version) FROM schema_migrations", &[]).await?.get(0);
    let known = MIGRATIONS.last().map_or(0, |m| m.0);
    if newest.unwrap_or(0) > known {
        bail!("the database has migration {} but this build only knows up to {known}", newest.unwrap_or(0));
    }
    let mut applied = Vec::new();
    for &(version, name, sql) in MIGRATIONS {
        let tx = c.transaction().await?;
        if tx.query_opt("SELECT 1 FROM schema_migrations WHERE version = $1", &[&version]).await?.is_some() {
            continue;
        }
        tx.batch_execute(sql).await.with_context(|| format!("migration {version:04}_{name}"))?;
        tx.execute("INSERT INTO schema_migrations (version, name) VALUES ($1, $2)", &[&version, &name]).await?;
        tx.commit().await?;
        tracing::info!(version, name, "applied migration");
        applied.push(version);
    }
    Ok(applied)
}
