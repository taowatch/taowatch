//! Alert rules: evaluating a rule against current data and delivering it to Telegram
//! through t69 (<https://t69.me>, one API key per user).
//!
//! A rule sends one message when its condition becomes true and is then marked as sent
//! (`alert_rules.sent`); it alerts again only after the condition has cleared (for claimable:
//! after a claim) and become true again. An "any validator" rule tracks each (wallet,
//! validator) position on its own. The loop lives in `indexer/src/alerts.rs`.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use rust_decimal::Decimal;
use sqlx::PgPool;
use sqlx::types::Uuid;

pub const T69_URL: &str = "https://t69.me";

/// HTTP client for t69. Needs a process-wide rustls crypto provider installed first.
#[derive(Clone)]
pub struct Notifier {
    http: reqwest::Client,
}

impl Notifier {
    pub fn new() -> Result<Self> {
        let http = reqwest::Client::builder().timeout(Duration::from_secs(15)).user_agent("taowatch").build().context("http client")?;
        Ok(Self { http })
    }

    /// Send one Telegram message through t69 with the user's API key.
    pub async fn send_t69(&self, api_key: &str, message: &str) -> Result<()> {
        let res = self
            .http
            .post(T69_URL)
            .header("X-API-Key", api_key)
            .json(&serde_json::json!({ "message": message }))
            .send()
            .await
            .context("t69 unreachable")?;
        let status = res.status();
        if !status.is_success() {
            let body = res.text().await.unwrap_or_default();
            let body: String = body.trim().chars().take(200).collect();
            if status.as_u16() == 401 || status.as_u16() == 403 {
                bail!("t69 rejected the API key ({status}) {body}");
            }
            bail!("t69 returned {status} {body}");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Rule {
    pub id: Uuid,
    pub user_id: Uuid,
    pub wallet_address: Option<String>,
    /// Only this validator's positions (claimable and claim metrics).
    pub hotkey: Option<String>,
    pub metric: String,
    pub op: String,
    pub threshold: Decimal,
    pub unit: String,
    pub channels: Vec<String>,
    pub active: bool,
    /// Keys of what was alerted and has not cleared since: "" for a plain rule,
    /// "<address>:<hotkey>" per position for an "any validator" rule.
    pub sent: Vec<String>,
}

pub const RULE_COLUMNS: &str = "id, user_id, wallet_address, hotkey, metric, op, threshold, unit, channels, active, sent";

pub fn metric_text(metric: &str) -> &str {
    match metric {
        "claimable_real_delta" => "claimable real Δ (24 h)",
        "claimable_level" => "claimable",
        "days_since_claim" => "days since last claim",
        "total_change_24h" => "total balance change (24 h)",
        "stake_removed" => "stake removed (24 h)",
        "source_offline" => "data source lag",
        m => m,
    }
}

pub fn unit_text(unit: &str) -> &str {
    match unit {
        "pct" => "%",
        "tao" => " τ",
        "days" => " days",
        "blocks" => " blocks",
        u => u,
    }
}

/// "claimable above 10 τ"
pub fn describe(r: &Rule) -> String {
    format!("{} {} {}{}", metric_text(&r.metric), r.op, r.threshold.normalize(), unit_text(&r.unit))
}

pub fn format_value(r: &Rule, v: Decimal) -> String {
    let dp = match r.unit.as_str() {
        "tao" => 4,
        "pct" | "days" => 1,
        _ => 0,
    };
    format!("{}{}", v.round_dp(dp).normalize(), unit_text(&r.unit))
}

pub fn holds(r: &Rule, v: Decimal) -> bool {
    match r.op.as_str() {
        "above" => v > r.threshold,
        "below" => v < r.threshold,
        _ => false,
    }
}

/// The wallets a rule covers: its own wallet, or all of the user's wallets.
async fn addresses(pool: &PgPool, r: &Rule) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT address FROM user_wallets WHERE user_id = $1 AND deleted_at IS NULL AND ($2::text IS NULL OR address = $2)",
    )
    .bind(r.user_id)
    .bind(&r.wallet_address)
    .fetch_all(pool)
    .await?)
}

/// `hotkey` value meaning "each validator on its own": the rule holds when it holds for any
/// single (wallet, validator) position. Only for `claimable_level`.
pub const ANY_VALIDATOR: &str = "*";

/// Metrics that can be limited to one validator.
pub const HOTKEY_METRICS: [&str; 4] = ["claimable_level", "claimable_real_delta", "days_since_claim", "stake_removed"];

fn short(a: &str) -> String {
    format!("{}…", &a[..8.min(a.len())])
}

/// "Main", "all wallets", "Main · Validator X".
pub async fn scope_label(pool: &PgPool, r: &Rule) -> Result<String> {
    let wallet = match &r.wallet_address {
        None => "all wallets".to_owned(),
        Some(a) => sqlx::query_scalar::<_, String>("SELECT label FROM user_wallets WHERE user_id = $1 AND address = $2")
            .bind(r.user_id)
            .bind(a)
            .fetch_optional(pool)
            .await?
            .unwrap_or_else(|| short(a)),
    };
    let Some(h) = &r.hotkey else { return Ok(wallet) };
    if h == ANY_VALIDATOR {
        // Name the position that decides the value.
        let addrs = addresses(pool, r).await?;
        return Ok(match extreme_position(pool, r, &addrs).await? {
            Some((_, a, hk)) => {
                let w: Option<String> = sqlx::query_scalar("SELECT label FROM user_wallets WHERE user_id = $1 AND address = $2")
                    .bind(r.user_id)
                    .bind(&a)
                    .fetch_optional(pool)
                    .await?;
                let v: Option<String> =
                    sqlx::query_scalar("SELECT label FROM validators WHERE hotkey = $1").bind(&hk).fetch_optional(pool).await?.flatten();
                format!("{} · validator {}", w.unwrap_or_else(|| short(&a)), v.unwrap_or_else(|| short(&hk)))
            }
            None => format!("{wallet} · any validator"),
        });
    }
    let label: Option<String> =
        sqlx::query_scalar("SELECT label FROM validators WHERE hotkey = $1").bind(h).fetch_optional(pool).await?.flatten();
    Ok(format!("{wallet} · validator {}", label.unwrap_or_else(|| short(h))))
}

fn pct(delta: Decimal, base: Decimal) -> Option<Decimal> {
    (base > Decimal::ZERO).then(|| delta / base * Decimal::ONE_HUNDRED)
}

/// The rule's metric now, in the rule's unit. `None` when there is not enough data.
pub async fn value(pool: &PgPool, r: &Rule) -> Result<Option<Decimal>> {
    if r.metric == "source_offline" {
        // Blocks behind: the live loop's reported lag, or the time since it last saw a block.
        let v: Option<Decimal> = sqlx::query_scalar(
            "SELECT greatest(coalesce(lag_blocks, 0), floor(extract(epoch FROM now() - seen_at) / 12))::numeric FROM chain_status WHERE id = 1 AND seen_at IS NOT NULL",
        )
        .fetch_optional(pool)
        .await?;
        return Ok(v);
    }
    let addrs = addresses(pool, r).await?;
    if addrs.is_empty() {
        return Ok(None);
    }
    let tao = r.unit == "tao";
    let hk = r.hotkey.as_deref();
    if hk == Some(ANY_VALIDATOR) {
        return Ok(if r.metric == "claimable_level" { extreme_position(pool, r, &addrs).await?.map(|(v, _, _)| v) } else { None });
    }
    if let Some(hk) = hk.filter(|_| r.metric.starts_with("claimable")) {
        return claimable_on_validator(pool, r, &addrs, hk, tao).await;
    }
    Ok(match r.metric.as_str() {
        "claimable_level" => sqlx::query_scalar("SELECT sum(claimable) FROM wallet_latest WHERE address = ANY($1)").bind(&addrs).fetch_one(pool).await?,
        "days_since_claim" => {
            sqlx::query_scalar("SELECT (extract(epoch FROM now() - max(ts)) / 86400)::numeric FROM claims WHERE address = ANY($1) AND ($2::text IS NULL OR hotkey = $2)")
                .bind(&addrs)
                .bind(hk)
                .fetch_one(pool)
                .await?
        }
        "stake_removed" => Some(
            sqlx::query_scalar(
                "SELECT coalesce(sum(amount), 0) FROM events WHERE address = ANY($1) AND kind = 'stake_removed' AND ts > now() - interval '24 hours' AND ($2::text IS NULL OR hotkey = $2)",
            )
            .bind(&addrs)
            .bind(hk)
            .fetch_one(pool)
            .await?,
        ),
        "claimable_real_delta" | "total_change_24h" => {
            let (now_total, now_claimable, n_now): (Option<Decimal>, Option<Decimal>, i64) = sqlx::query_as(
                "SELECT sum(free + stake + coalesce(claimable, 0)), sum(claimable), count(*) FROM wallet_latest WHERE address = ANY($1)",
            )
            .bind(&addrs)
            .fetch_one(pool)
            .await?;
            // 24 h ago: newest snapshot per wallet that is at least 24 h old (as on the dashboard).
            let (old_total, old_claimable, n_old): (Option<Decimal>, Option<Decimal>, i64) = sqlx::query_as(
                "SELECT sum(free + stake + coalesce(claimable, 0)), sum(claimable), count(*) FROM (
                     SELECT DISTINCT ON (address) free, stake, claimable FROM snapshots
                     WHERE address = ANY($1) AND ts BETWEEN now() - interval '36 hours' AND now() - interval '24 hours' ORDER BY address, ts DESC) t",
            )
            .bind(&addrs)
            .fetch_one(pool)
            .await?;
            if n_now as usize != addrs.len() || n_old as usize != addrs.len() {
                return Ok(None);
            }
            if r.metric == "total_change_24h" {
                let (Some(now), Some(old)) = (now_total, old_total) else { return Ok(None) };
                if tao { Some(now - old) } else { pct(now - old, old) }
            } else {
                let (Some(now), Some(old)) = (now_claimable, old_claimable) else { return Ok(None) };
                let claimed: Decimal =
                    sqlx::query_scalar("SELECT coalesce(sum(amount), 0) FROM claims WHERE address = ANY($1) AND ts > now() - interval '24 hours'")
                        .bind(&addrs)
                        .fetch_one(pool)
                        .await?;
                let delta = now - old + claimed;
                if tao { Some(delta) } else { pct(delta, old) }
            }
        }
        _ => None,
    })
}

/// The (wallet, validator) position with the highest claimable (lowest for a "below" rule):
/// (claimable, address, hotkey).
async fn extreme_position(pool: &PgPool, r: &Rule, addrs: &[String]) -> Result<Option<(Decimal, String, String)>> {
    let order = if r.op == "below" { "ASC" } else { "DESC" };
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT sum(accrued) AS v, address, hotkey FROM positions_latest
         WHERE address = ANY($1) AND accrued IS NOT NULL GROUP BY address, hotkey ORDER BY v {order} LIMIT 1"
    )))
    .bind(addrs)
    .fetch_optional(pool)
    .await?)
}

/// Claimable (accrued) on one validator, summed over the rule's wallets: the level now, or its
/// 24 h change plus what was claimed from that validator meanwhile.
async fn claimable_on_validator(pool: &PgPool, r: &Rule, addrs: &[String], hk: &str, tao: bool) -> Result<Option<Decimal>> {
    let now: Option<Decimal> = sqlx::query_scalar("SELECT sum(accrued) FROM positions_latest WHERE address = ANY($1) AND hotkey = $2")
        .bind(addrs)
        .bind(hk)
        .fetch_one(pool)
        .await?;
    if r.metric == "claimable_level" {
        return Ok(now);
    }
    let old: Option<Decimal> = sqlx::query_scalar(
        "SELECT sum(accrued) FROM (
             SELECT DISTINCT ON (address, netuid) accrued FROM position_snapshots
             WHERE address = ANY($1) AND hotkey = $2 AND ts BETWEEN now() - interval '36 hours' AND now() - interval '24 hours'
             ORDER BY address, netuid, ts DESC) t",
    )
    .bind(addrs)
    .bind(hk)
    .fetch_one(pool)
    .await?;
    let (Some(now), Some(old)) = (now, old) else { return Ok(None) };
    let claimed: Decimal = sqlx::query_scalar(
        "SELECT coalesce(sum(amount), 0) FROM claims WHERE address = ANY($1) AND hotkey = $2 AND ts > now() - interval '24 hours'",
    )
    .bind(addrs)
    .bind(hk)
    .fetch_one(pool)
    .await?;
    let delta = now - old + claimed;
    Ok(if tao { Some(delta) } else { pct(delta, old) })
}

/// The Telegram text for a rule that fired (or a test of it).
pub fn message(r: &Rule, scope: &str, v: Option<Decimal>, test: bool) -> String {
    let now = v.map(|v| format_value(r, v)).unwrap_or_else(|| "no data yet".into());
    if test {
        let state = match v {
            Some(v) if holds(r, v) => "condition met now",
            Some(_) => "condition not met now",
            None => "cannot evaluate yet",
        };
        format!("🧪 TaoWatch test alert\n{}\n{scope} · now {now} ({state})", describe(r))
    } else {
        format!("🔔 TaoWatch alert\n{}\n{scope} · now {now}", describe(r))
    }
}

/// Something a rule alerts on right now: (key, value, "wallet · validator").
pub type Trigger = (String, Decimal, String);

/// claimable, address, hotkey, wallet label, validator label
type PositionRow = (Decimal, String, String, Option<String>, Option<String>);

/// What the rule holds for now; `None` when there is not enough data to tell.
pub async fn triggers(pool: &PgPool, r: &Rule) -> Result<Option<Vec<Trigger>>> {
    if r.hotkey.as_deref() == Some(ANY_VALIDATOR) && r.metric == "claimable_level" {
        let addrs = addresses(pool, r).await?;
        if addrs.is_empty() {
            return Ok(None);
        }
        let rows: Vec<PositionRow> = sqlx::query_as(
            "SELECT sum(p.accrued), p.address, p.hotkey, min(u.label), min(v.label) FROM positions_latest p
             LEFT JOIN user_wallets u ON u.address = p.address AND u.user_id = $2
             LEFT JOIN validators v ON v.hotkey = p.hotkey
             WHERE p.address = ANY($1) AND p.accrued IS NOT NULL GROUP BY p.address, p.hotkey",
        )
        .bind(&addrs)
        .bind(r.user_id)
        .fetch_all(pool)
        .await?;
        let mut out: Vec<Trigger> = rows
            .into_iter()
            .filter(|(v, ..)| holds(r, *v))
            .map(|(v, a, h, wl, vl)| {
                let label = format!("{} · validator {}", wl.unwrap_or_else(|| short(&a)), vl.unwrap_or_else(|| short(&h)));
                (format!("{a}:{h}"), v, label)
            })
            .collect();
        out.sort_by_key(|t| std::cmp::Reverse(t.1));
        return Ok(Some(out));
    }
    let Some(v) = value(pool, r).await? else { return Ok(None) };
    Ok(Some(if holds(r, v) { vec![(String::new(), v, scope_label(pool, r).await?)] } else { vec![] }))
}

/// The Telegram text for triggers that just became true.
pub fn fired_message(r: &Rule, items: &[Trigger]) -> String {
    let lines: Vec<String> = items.iter().map(|(_, v, label)| format!("{label} · now {}", format_value(r, *v))).collect();
    format!("🔔 TaoWatch alert\n{}\n{}", describe(r), lines.join("\n"))
}

pub async fn t69_key(pool: &PgPool, user_id: Uuid) -> Result<Option<String>> {
    Ok(sqlx::query_scalar("SELECT api_key FROM notify_t69 WHERE user_id = $1").bind(user_id).fetch_optional(pool).await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(op: &str, t: i64, unit: &str) -> Rule {
        Rule {
            id: Uuid::nil(),
            user_id: Uuid::nil(),
            wallet_address: None,
            hotkey: None,
            metric: "claimable_level".into(),
            op: op.into(),
            threshold: Decimal::from(t),
            unit: unit.into(),
            channels: vec!["telegram".into()],
            active: false,
            sent: vec![],
        }
    }

    #[test]
    fn conditions_and_text() {
        let r = rule("above", 10, "tao");
        assert!(holds(&r, Decimal::new(105, 1)));
        assert!(!holds(&r, Decimal::from(10)));
        assert!(holds(&rule("below", -10, "pct"), Decimal::from(-11)));
        assert_eq!(describe(&r), "claimable above 10 τ");
        assert_eq!(format_value(&r, Decimal::new(123456789, 7)), "12.3457 τ");
        assert!(message(&r, "all wallets", Some(Decimal::from(12)), true).contains("condition met now"));
    }
}
