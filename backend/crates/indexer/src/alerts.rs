//! Alert loop: every few minutes, evaluate the enabled rules and send the ones that just
//! became true to Telegram through t69.

use std::time::Duration;

use anyhow::Result;
use rust_decimal::Decimal;
use sqlx::PgPool;
use taowatch_core::alerts::{self, Notifier, RULE_COLUMNS, Rule};
use tracing::{info, warn};

const EVERY: Duration = Duration::from_secs(300);

pub async fn run(pool: PgPool) -> Result<()> {
    let notifier = Notifier::new()?;
    // Let the live loop write fresh data first.
    tokio::time::sleep(Duration::from_secs(60)).await;
    loop {
        if let Err(e) = tick(&pool, &notifier).await {
            warn!(error = %format!("{e:#}"), "alert check failed");
        }
        tokio::time::sleep(EVERY).await;
    }
}

async fn tick(pool: &PgPool, notifier: &Notifier) -> Result<()> {
    let rules: Vec<Rule> =
        sqlx::query_as(sqlx::AssertSqlSafe(format!("SELECT {RULE_COLUMNS} FROM alert_rules WHERE enabled ORDER BY created_at")))
            .fetch_all(pool)
            .await?;
    for r in rules {
        if let Err(e) = check(pool, notifier, &r).await {
            warn!(rule = %r.id, error = %format!("{e:#}"), "alert rule failed");
        }
    }
    Ok(())
}

async fn check(pool: &PgPool, notifier: &Notifier, r: &Rule) -> Result<()> {
    let Some(v) = alerts::value(pool, r).await? else { return Ok(()) };
    let now = alerts::holds(r, v);
    if now == r.active {
        return Ok(());
    }
    sqlx::query("UPDATE alert_rules SET active = $2 WHERE id = $1").bind(r.id).bind(now).execute(pool).await?;
    if !now {
        return Ok(());
    }
    // Became true: fire, unless it already fired within the cooldown (a flapping value).
    let recent: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM alert_fires f JOIN alert_rules r ON r.id = f.rule_id WHERE f.rule_id = $1 AND f.fired_at > now() - r.cooldown)")
            .bind(r.id)
            .fetch_one(pool)
            .await?;
    if recent {
        return Ok(());
    }
    let delivered = deliver(pool, notifier, r, v).await;
    sqlx::query("INSERT INTO alert_fires (rule_id, fired_at, value, delivered_to) VALUES ($1, now(), $2, $3) ON CONFLICT DO NOTHING")
        .bind(r.id)
        .bind(v)
        .bind(&delivered)
        .execute(pool)
        .await?;
    info!(rule = %r.id, value = %v, delivered = ?delivered, "alert fired");
    Ok(())
}

/// Channels the message reached.
async fn deliver(pool: &PgPool, notifier: &Notifier, r: &Rule, v: Decimal) -> Vec<String> {
    let mut out = vec![];
    if r.channels.iter().any(|c| c == "telegram") {
        match alerts::t69_key(pool, r.user_id).await {
            Ok(Some(key)) => {
                let scope = alerts::scope_label(pool, r).await.unwrap_or_else(|_| "wallet".into());
                match notifier.send_t69(&key, &alerts::message(r, &scope, Some(v), false)).await {
                    Ok(()) => out.push("telegram".to_owned()),
                    Err(e) => warn!(rule = %r.id, error = %format!("{e:#}"), "telegram delivery failed"),
                }
            }
            Ok(None) => {}
            Err(e) => warn!(rule = %r.id, error = %format!("{e:#}"), "t69 key lookup failed"),
        }
    }
    out
}
