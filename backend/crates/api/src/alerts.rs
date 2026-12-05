//! Alert rules (CRUD), the t69 (Telegram) settings and test messages. The indexer evaluates
//! the rules and sends them (`indexer/src/alerts.rs`).

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

use taowatch_core::alerts;

use crate::auth::AuthUser;
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;

pub const METRICS: [&str; 6] =
    ["claimable_real_delta", "claimable_level", "days_since_claim", "total_change_24h", "stake_removed", "source_offline"];
const OPS: [&str; 2] = ["below", "above"];
// Amounts are in TAO only (older rules may still use pct).
const UNITS: [&str; 3] = ["tao", "days", "blocks"];
const CHANNELS: [&str; 1] = ["telegram"];

#[derive(Serialize, sqlx::FromRow)]
pub struct Rule {
    id: Uuid,
    wallet_address: Option<String>,
    hotkey: Option<String>,
    hotkey_label: Option<String>,
    metric: String,
    op: String,
    threshold: Decimal,
    unit: String,
    channels: Vec<String>,
    enabled: bool,
    /// The condition is true now (as of the indexer's last check).
    active: bool,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    last_fired: Option<OffsetDateTime>,
    /// Alerted items still above the threshold (not claimed yet): no new message for them.
    waiting: i32,
}

const COLS: &str = "id, wallet_address, hotkey, (SELECT label FROM validators v WHERE v.hotkey = alert_rules.hotkey) AS hotkey_label, metric, op, threshold, unit, channels, enabled, active, created_at,
    (SELECT max(fired_at) FROM alert_fires f WHERE f.rule_id = alert_rules.id) AS last_fired,
    cardinality(sent) AS waiting";

#[derive(Deserialize)]
pub struct NewRule {
    wallet_address: Option<String>,
    hotkey: Option<String>,
    metric: String,
    op: String,
    threshold: Decimal,
    unit: String,
    channels: Option<Vec<String>>,
}

#[derive(Deserialize)]
pub struct PatchRule {
    enabled: Option<bool>,
    op: Option<String>,
    threshold: Option<Decimal>,
}

fn check(field: &str, v: &str, allowed: &[&str]) -> ApiResult<()> {
    if allowed.contains(&v) { Ok(()) } else { Err(ApiError::bad_request(format!("{field} must be one of {}", allowed.join(", ")))) }
}

pub async fn list(State(s): State<AppState>, user: AuthUser) -> ApiResult<Json<Vec<Rule>>> {
    Ok(Json(
        sqlx::query_as::<_, Rule>(sqlx::AssertSqlSafe(format!("SELECT {COLS} FROM alert_rules WHERE user_id = $1 ORDER BY created_at")))
            .bind(user.id)
            .fetch_all(&s.pool)
            .await?,
    ))
}

pub async fn create(State(s): State<AppState>, user: AuthUser, Json(r): Json<NewRule>) -> ApiResult<(StatusCode, Json<Rule>)> {
    check("metric", &r.metric, &METRICS)?;
    check("op", &r.op, &OPS)?;
    check("unit", &r.unit, &UNITS)?;
    let channels = r.channels.unwrap_or_else(|| vec!["telegram".into()]);
    for c in &channels {
        check("channel", c, &CHANNELS)?;
    }
    if let Some(a) = &r.wallet_address {
        let owns: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM user_wallets WHERE user_id = $1 AND address = $2 AND deleted_at IS NULL)")
                .bind(user.id)
                .bind(a)
                .fetch_one(&s.pool)
                .await?;
        if !owns {
            return Err(ApiError::not_found("wallet not found"));
        }
    }
    let hotkey = r.hotkey.as_deref().map(str::trim).filter(|h| !h.is_empty());
    if hotkey == Some(alerts::ANY_VALIDATOR) {
        if r.metric != "claimable_level" {
            return Err(ApiError::bad_request("\"any validator\" works with claimable level only"));
        }
    } else if let Some(h) = hotkey {
        if !alerts::HOTKEY_METRICS.contains(&r.metric.as_str()) {
            return Err(ApiError::bad_request("this metric cannot be limited to one validator"));
        }
        // A validator the user's wallets have (or had) stake with.
        let known: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM positions_latest p JOIN user_wallets u ON u.address = p.address
                            WHERE u.user_id = $1 AND u.deleted_at IS NULL AND p.hotkey = $2)
                 OR EXISTS (SELECT 1 FROM claims c JOIN user_wallets u ON u.address = c.address
                            WHERE u.user_id = $1 AND u.deleted_at IS NULL AND c.hotkey = $2)",
        )
        .bind(user.id)
        .bind(h)
        .fetch_one(&s.pool)
        .await?;
        if !known {
            return Err(ApiError::not_found("validator not found in your wallets"));
        }
    }
    let rule = sqlx::query_as::<_, Rule>(sqlx::AssertSqlSafe(format!(
        "INSERT INTO alert_rules (id, user_id, wallet_address, hotkey, metric, op, threshold, unit, channels)
         VALUES ($1, $2, $3, $9, $4, $5, $6, $7, $8) RETURNING {COLS}"
    )))
    .bind(Uuid::new_v4())
    .bind(user.id)
    .bind(&r.wallet_address)
    .bind(&r.metric)
    .bind(&r.op)
    .bind(r.threshold)
    .bind(&r.unit)
    .bind(&channels)
    .bind(hotkey)
    .fetch_one(&s.pool)
    .await?;
    Ok((StatusCode::CREATED, Json(rule)))
}

pub async fn patch(State(s): State<AppState>, user: AuthUser, Path(id): Path<Uuid>, Json(p): Json<PatchRule>) -> ApiResult<Json<Rule>> {
    if let Some(op) = &p.op {
        check("op", op, &OPS)?;
    }
    // A changed condition is re-evaluated from scratch: it fires again if it holds.
    sqlx::query_as::<_, Rule>(sqlx::AssertSqlSafe(format!(
        "UPDATE alert_rules SET enabled = coalesce($3, enabled), op = coalesce($4, op), threshold = coalesce($5, threshold),
                active = CASE WHEN $4::text IS NULL AND $5::numeric IS NULL THEN active ELSE false END,
                sent = CASE WHEN $4::text IS NULL AND $5::numeric IS NULL THEN sent ELSE '{{}}' END
         WHERE id = $1 AND user_id = $2 RETURNING {COLS}"
    )))
    .bind(id)
    .bind(user.id)
    .bind(p.enabled)
    .bind(&p.op)
    .bind(p.threshold)
    .fetch_optional(&s.pool)
    .await?
    .map(Json)
    .ok_or_else(|| ApiError::not_found("rule not found"))
}

pub async fn delete(State(s): State<AppState>, user: AuthUser, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    let n = sqlx::query("DELETE FROM alert_rules WHERE id = $1 AND user_id = $2")
        .bind(id)
        .bind(user.id)
        .execute(&s.pool)
        .await?
        .rows_affected();
    if n == 0 { Err(ApiError::not_found("rule not found")) } else { Ok(StatusCode::NO_CONTENT) }
}

// ── Telegram via t69 ───────────────────────────────────────────────────────

#[derive(Serialize)]
pub struct NotifySettings {
    t69: T69Status,
}

#[derive(Serialize)]
pub struct T69Status {
    configured: bool,
    /// Last 4 characters of the saved key; the key itself is never sent back.
    key_hint: Option<String>,
    #[serde(with = "time::serde::rfc3339::option")]
    updated_at: Option<OffsetDateTime>,
}

#[derive(Deserialize)]
pub struct T69Key {
    api_key: Option<String>,
}

fn clean_key(k: &str) -> ApiResult<String> {
    let k = k.trim();
    if k.is_empty() || k.len() > 256 || k.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(ApiError::bad_request("enter the API key from t69"));
    }
    Ok(k.to_owned())
}

fn upstream(e: anyhow::Error) -> ApiError {
    ApiError(StatusCode::BAD_GATEWAY, format!("{e:#}"))
}

pub async fn notify_settings(State(s): State<AppState>, user: AuthUser) -> ApiResult<Json<NotifySettings>> {
    let row: Option<(String, OffsetDateTime)> =
        sqlx::query_as("SELECT api_key, updated_at FROM notify_t69 WHERE user_id = $1").bind(user.id).fetch_optional(&s.pool).await?;
    Ok(Json(NotifySettings {
        t69: T69Status {
            configured: row.is_some(),
            key_hint: row.as_ref().map(|(k, _)| k.chars().rev().take(4).collect::<Vec<_>>().into_iter().rev().collect()),
            updated_at: row.map(|(_, t)| t),
        },
    }))
}

pub async fn save_t69(State(s): State<AppState>, user: AuthUser, Json(b): Json<T69Key>) -> ApiResult<StatusCode> {
    let key = clean_key(b.api_key.as_deref().unwrap_or_default())?;
    sqlx::query(
        "INSERT INTO notify_t69 (user_id, api_key) VALUES ($1, $2)
         ON CONFLICT (user_id) DO UPDATE SET api_key = EXCLUDED.api_key, updated_at = now()",
    )
    .bind(user.id)
    .bind(&key)
    .execute(&s.pool)
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn delete_t69(State(s): State<AppState>, user: AuthUser) -> ApiResult<StatusCode> {
    sqlx::query("DELETE FROM notify_t69 WHERE user_id = $1").bind(user.id).execute(&s.pool).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Send a test message: with the key in the body (before saving it) or the saved key.
pub async fn test_t69(State(s): State<AppState>, user: AuthUser, Json(b): Json<T69Key>) -> ApiResult<StatusCode> {
    let key = match b.api_key.as_deref().map(str::trim).filter(|k| !k.is_empty()) {
        Some(k) => clean_key(k)?,
        None => alerts::t69_key(&s.pool, user.id).await?.ok_or_else(|| ApiError::bad_request("save a t69 API key first"))?,
    };
    let msg = format!("✅ TaoWatch test message for {}\nTelegram alerts are working.", user.username);
    s.notifier.send_t69(&key, &msg).await.map_err(upstream)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Send one rule to Telegram now, with its current value, whether or not it holds.
pub async fn test_rule(State(s): State<AppState>, user: AuthUser, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    let rule: alerts::Rule =
        sqlx::query_as(sqlx::AssertSqlSafe(format!("SELECT {} FROM alert_rules WHERE id = $1 AND user_id = $2", alerts::RULE_COLUMNS)))
            .bind(id)
            .bind(user.id)
            .fetch_optional(&s.pool)
            .await?
            .ok_or_else(|| ApiError::not_found("rule not found"))?;
    let key = alerts::t69_key(&s.pool, user.id).await?.ok_or_else(|| ApiError::bad_request("save a t69 API key first (Settings)"))?;
    let v = alerts::value(&s.pool, &rule).await?;
    let scope = alerts::scope_label(&s.pool, &rule).await?;
    s.notifier.send_t69(&key, &alerts::message(&rule, &scope, v, true)).await.map_err(upstream)?;
    Ok(StatusCode::NO_CONTENT)
}
