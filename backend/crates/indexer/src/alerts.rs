//! Alert loop: every few minutes, evaluate the enabled rules and send to Telegram (t69) what
//! newly holds. Something already alerted is not sent again until it has cleared.

use std::time::Duration;

use anyhow::Result;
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

/// Alert on what holds now and was not alerted before; forget what has cleared (a claim
/// brought it back under the threshold), so it alerts again next time it holds. If nothing
/// could be delivered (no t69 key yet, t69 down), it retries on the next check.
async fn check(pool: &PgPool, notifier: &Notifier, r: &Rule) -> Result<()> {
    let Some(items) = alerts::triggers(pool, r).await? else { return Ok(()) };
    let holding: Vec<String> = items.iter().map(|(k, ..)| k.clone()).collect();
    let new: Vec<alerts::Trigger> = items.into_iter().filter(|(k, ..)| !r.sent.contains(k)).collect();
    let mut sent: Vec<String> = r.sent.iter().filter(|k| holding.contains(k)).cloned().collect();
    if !new.is_empty() {
        let delivered = deliver(pool, notifier, r, &alerts::fired_message(r, &new)).await;
        if !delivered.is_empty() {
            let top = new.iter().map(|(_, v, _)| *v).max().unwrap_or_default();
            sqlx::query(
                "INSERT INTO alert_fires (rule_id, fired_at, value, delivered_to) VALUES ($1, now(), $2, $3) ON CONFLICT DO NOTHING",
            )
            .bind(r.id)
            .bind(top)
            .bind(&delivered)
            .execute(pool)
            .await?;
            sent.extend(new.iter().map(|(k, ..)| k.clone()));
            info!(rule = %r.id, value = %top, n = new.len(), delivered = ?delivered, "alert sent");
        }
    }
    let active = !holding.is_empty();
    if sent != r.sent || active != r.active {
        sqlx::query("UPDATE alert_rules SET sent = $2, active = $3 WHERE id = $1")
            .bind(r.id)
            .bind(&sent)
            .bind(active)
            .execute(pool)
            .await?;
    }
    Ok(())
}

/// Channels the message reached.
async fn deliver(pool: &PgPool, notifier: &Notifier, r: &Rule, message: &str) -> Vec<String> {
    let mut out = vec![];
    if r.channels.iter().any(|c| c == "telegram") {
        match alerts::t69_key(pool, r.user_id).await {
            Ok(Some(key)) => match notifier.send_t69(&key, message).await {
                Ok(()) => out.push("telegram".to_owned()),
                Err(e) => warn!(rule = %r.id, error = %format!("{e:#}"), "telegram delivery failed"),
            },
            Ok(None) => {}
            Err(e) => warn!(rule = %r.id, error = %format!("{e:#}"), "t69 key lookup failed"),
        }
    }
    out
}
