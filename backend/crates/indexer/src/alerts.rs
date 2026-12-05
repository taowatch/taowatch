//! Alert loop: every few minutes, evaluate the enabled rules and send the ones whose condition
//! holds to Telegram through t69, once: a rule that fired is switched off.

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

/// A rule is one-shot: once its message is delivered it is switched off. Turning it back on
/// arms it again. If nothing could be delivered (no t69 key yet, t69 down), it retries on the
/// next check.
async fn check(pool: &PgPool, notifier: &Notifier, r: &Rule) -> Result<()> {
    let Some(v) = alerts::value(pool, r).await? else { return Ok(()) };
    let now = alerts::holds(r, v);
    if now != r.active {
        sqlx::query("UPDATE alert_rules SET active = $2 WHERE id = $1").bind(r.id).bind(now).execute(pool).await?;
    }
    if !now {
        return Ok(());
    }
    let delivered = deliver(pool, notifier, r, v).await;
    if delivered.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    sqlx::query("INSERT INTO alert_fires (rule_id, fired_at, value, delivered_to) VALUES ($1, now(), $2, $3) ON CONFLICT DO NOTHING")
        .bind(r.id)
        .bind(v)
        .bind(&delivered)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE alert_rules SET enabled = false WHERE id = $1").bind(r.id).execute(&mut *tx).await?;
    tx.commit().await?;
    info!(rule = %r.id, value = %v, delivered = ?delivered, "alert fired, rule switched off");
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
