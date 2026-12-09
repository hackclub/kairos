use anyhow::{bail, Result};
use deadpool_postgres::Pool;
use serde_json::json;

use crate::audit;
use crate::auth::User;
use crate::util::Refused;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Audience {
    Off,
    Admins,
    Everyone,
}

impl Audience {
    pub const ALL: [Audience; 3] = [Audience::Off, Audience::Admins, Audience::Everyone];

    pub fn name(self) -> &'static str {
        match self {
            Audience::Off => "off",
            Audience::Admins => "admins",
            Audience::Everyone => "everyone",
        }
    }

    pub fn parse(s: &str) -> Option<Audience> {
        Audience::ALL.into_iter().find(|a| a.name() == s)
    }

    pub fn label(self) -> &'static str {
        match self {
            Audience::Off => "Off",
            Audience::Admins => "Admins",
            Audience::Everyone => "Everyone",
        }
    }

    pub fn allows(self, user: &User) -> bool {
        match self {
            Audience::Off => false,
            Audience::Admins => user.is_admin(),
            Audience::Everyone => true,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Flag {
    HackatimeSync,
}

impl Flag {
    pub const ALL: [Flag; 1] = [Flag::HackatimeSync];

    pub fn name(self) -> &'static str {
        match self {
            Flag::HackatimeSync => "hackatime_sync",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Flag::HackatimeSync => "Hackatime sync",
        }
    }

    pub fn default_audience(self) -> Audience {
        match self {
            Flag::HackatimeSync => Audience::Admins,
        }
    }

    pub fn parse(s: &str) -> Option<Flag> {
        Flag::ALL.into_iter().find(|f| f.name() == s)
    }
}

pub struct FlagRow {
    pub flag: Flag,
    pub audience: Audience,
    pub by: Option<String>,
    pub at: Option<String>,
}

pub async fn audience(pool: &Pool, flag: Flag) -> Result<Audience> {
    let row = pool.get().await?.query_opt("SELECT audience FROM flags WHERE name = $1", &[&flag.name()]).await?;
    Ok(row.and_then(|r| Audience::parse(&r.get::<_, String>(0))).unwrap_or(flag.default_audience()))
}

pub async fn enabled_for(pool: &Pool, flag: Flag, user: &User) -> Result<bool> {
    Ok(audience(pool, flag).await?.allows(user))
}

pub async fn all(pool: &Pool) -> Result<Vec<FlagRow>> {
    let rows = pool
        .get()
        .await?
        .query(
            "SELECT f.name, f.audience, u.username, to_char(f.updated_at, 'YYYY-MM-DD HH24:MI')
             FROM flags f LEFT JOIN users u ON u.id = f.updated_by",
            &[],
        )
        .await?;
    Ok(Flag::ALL
        .into_iter()
        .map(|flag| {
            let row = rows.iter().find(|r| r.get::<_, String>(0) == flag.name());
            let audience = row.and_then(|r| Audience::parse(&r.get::<_, String>(1)));
            FlagRow {
                flag,
                audience: audience.unwrap_or(flag.default_audience()),
                by: row.and_then(|r| r.get(2)),
                at: row.map(|r| r.get(3)),
            }
        })
        .collect())
}

pub async fn set(pool: &Pool, actor: &User, flag: Flag, to: Audience) -> Result<()> {
    if !actor.is_superadmin() {
        bail!(Refused("only a superadmin can change flags".into()));
    }
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let from = tx
        .query_opt("SELECT audience FROM flags WHERE name = $1 FOR UPDATE", &[&flag.name()])
        .await?
        .and_then(|r| Audience::parse(&r.get::<_, String>(0)))
        .unwrap_or(flag.default_audience());
    tx.execute(
        "INSERT INTO flags (name, audience, updated_by, updated_at) VALUES ($1, $2, $3, now())
         ON CONFLICT (name) DO UPDATE SET audience = EXCLUDED.audience, updated_by = EXCLUDED.updated_by, updated_at = EXCLUDED.updated_at",
        &[&flag.name(), &to.name(), &actor.id],
    )
    .await?;
    audit::log(&tx, Some(actor.id), "flag.set", None, json!({ "flag": flag.name(), "from": from.name(), "to": to.name() })).await?;
    tx.commit().await?;
    Ok(())
}
