use std::time::Duration;

use crate::St;

const EVERY: Duration = Duration::from_secs(300);
const SYNC_EVERY: Duration = Duration::from_secs(300);
const IDLE: Duration = Duration::from_secs(60);

pub async fn cleanup(st: &St) -> anyhow::Result<()> {
    let c = st.pool.get().await?;
    c.execute("DELETE FROM web_sessions WHERE expires_at < now()", &[]).await?;
    c.execute("DELETE FROM auth_flows WHERE expires_at < now()", &[]).await?;
    c.execute("DELETE FROM hackatime_flows WHERE expires_at < now()", &[]).await?;
    c.execute("DELETE FROM device_codes WHERE expires_at < now() - interval '1 hour'", &[]).await?;
    c.execute("DELETE FROM device_grants WHERE expires_at < now()", &[]).await?;
    st.limits.cleanup();
    if let Some(m) = &st.mock {
        m.cleanup();
    }
    Ok(())
}

pub fn spawn(st: St) {
    crate::prices::spawn(st.clone());
    let pool = st.pool.clone();
    tokio::spawn(async move {
        match crate::credit::rebuild_stale(&pool).await {
            Ok(0) => {}
            Ok(n) => tracing::info!(users = n, revision = kairos_core::credit::REVISION, "rebuilt stored credit"),
            Err(e) => tracing::warn!(error = format!("{e:#}"), "credit rebuild stopped"),
        }
    });
    let pool = st.pool.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(IDLE);
        loop {
            tick.tick().await;
            crate::db::close_idle(&pool, IDLE);
        }
    });
    if st.hackatime_key.is_some() {
        let st = st.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(SYNC_EVERY);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                match crate::hackatime_sync::run(&st, crate::util::now()).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(beats = n, "sent time to hackatime"),
                    Err(e) => tracing::warn!(error = format!("{e:#}"), "hackatime sync stopped"),
                }
            }
        });
    }
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(EVERY);
        loop {
            tick.tick().await;
            if let Err(e) = cleanup(&st).await {
                tracing::warn!(error = format!("{e:#}"), "cleanup failed");
            }
            if let Err(e) = crate::credit::recount_later(&st).await {
                tracing::warn!(error = format!("{e:#}"), "recount stopped");
            }
            match crate::frames::cleanup(&st).await {
                Ok(0) => {}
                Ok(n) => tracing::info!(pictures = n, "removed deleted frames from storage"),
                Err(e) => tracing::warn!(error = format!("{e:#}"), "frames cleanup stopped"),
            }
        }
    });
}
