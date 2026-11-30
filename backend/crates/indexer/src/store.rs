//! All database writes of the indexer.

use anyhow::Result;
use rust_decimal::Decimal;
use sqlx::{PgPool, Postgres, Transaction};
use taowatch_core::chain::{EventKind, WalletEvent, WalletSnapshot};
use taowatch_core::rao_to_tao;
use time::OffsetDateTime;

fn tao(rao: u64) -> Decimal {
    rao_to_tao(rao as u128)
}

/// Signed RAO (basket bookkeeping can dip below zero) as TAO.
fn signed_tao(rao: i64) -> Decimal {
    Decimal::new(rao, 9)
}

pub fn ts(ms: u64) -> Result<OffsetDateTime> {
    Ok(OffsetDateTime::from_unix_timestamp_nanos(ms as i128 * 1_000_000)?)
}

pub async fn tracked_addresses(pool: &PgPool) -> Result<Vec<String>> {
    // Wallets someone still tracks, plus CLI-tracked ones that no user owns.
    Ok(sqlx::query_scalar(
        "SELECT w.address FROM wallets w
         WHERE EXISTS (SELECT 1 FROM user_wallets uw WHERE uw.address = w.address AND uw.deleted_at IS NULL)
            OR NOT EXISTS (SELECT 1 FROM user_wallets uw WHERE uw.address = w.address)
         ORDER BY w.address",
    )
    .fetch_all(pool)
    .await?)
}

/// Last block the live loop finished, to resume after a restart.
pub async fn live_block(pool: &PgPool) -> Result<Option<u32>> {
    let b: Option<i64> = sqlx::query_scalar("SELECT live_block FROM chain_status WHERE id = 1").fetch_one(pool).await?;
    Ok(b.and_then(|b| u32::try_from(b).ok()))
}

pub async fn set_chain_status(pool: &PgPool, block: u32, block_ts_ms: u64) -> Result<()> {
    let lag = ((OffsetDateTime::now_utc() - ts(block_ts_ms)?).whole_seconds() / 12).max(0) as i32;
    sqlx::query("UPDATE chain_status SET live_block = $1, live_ts = $2, seen_at = now(), lag_blocks = $3 WHERE id = 1")
        .bind(block as i64)
        .bind(ts(block_ts_ms)?)
        .bind(lag)
        .execute(pool)
        .await?;
    notify(pool, "chain_status", &block.to_string()).await
}

pub async fn set_archive_ok(pool: &PgPool, ok: bool) -> Result<()> {
    sqlx::query("UPDATE chain_status SET archive_ok = $1 WHERE id = 1").bind(ok).execute(pool).await?;
    Ok(())
}

pub async fn notify(pool: &PgPool, channel: &str, payload: &str) -> Result<()> {
    sqlx::query("SELECT pg_notify($1, $2)").bind(channel).bind(payload).execute(pool).await?;
    Ok(())
}

/// Replace the current state of one wallet.
pub async fn store_latest(pool: &PgPool, address: &str, s: &WalletSnapshot) -> Result<()> {
    let mut tx = pool.begin().await?;
    // claimed_total = TAO actually received, i.e. the sum of confirmed claim events.
    sqlx::query(
        "INSERT INTO wallet_latest (address, block, ts, free, stake, claimable, redeemable, claimed_total, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, (SELECT coalesce(sum(amount), 0) FROM claims WHERE address = $1), now())
         ON CONFLICT (address) DO UPDATE SET block = EXCLUDED.block, ts = EXCLUDED.ts, free = EXCLUDED.free,
           stake = EXCLUDED.stake, claimable = EXCLUDED.claimable, redeemable = EXCLUDED.redeemable,
           claimed_total = EXCLUDED.claimed_total, updated_at = now()
         WHERE wallet_latest.block <= EXCLUDED.block",
    )
    .bind(address)
    .bind(s.block as i64)
    .bind(ts(s.timestamp_ms)?)
    .bind(rao_to_tao(s.free_rao))
    .bind(rao_to_tao(s.stake_rao()))
    .bind(s.claimable_rao.map(tao))
    .bind(s.redeemable_rao().map(tao))
    .execute(&mut *tx)
    .await?;

    // Keep last-claim fields (filled by events / backfill) across rewrites.
    sqlx::query(
        "DELETE FROM positions_latest p WHERE p.address = $1
           AND NOT (p.hotkey, p.netuid) IN (SELECT * FROM UNNEST($2::text[], $3::int[]))",
    )
    .bind(address)
    .bind(s.positions.iter().map(|p| p.hotkey.to_string()).collect::<Vec<_>>())
    .bind(s.positions.iter().map(|p| p.netuid as i32).collect::<Vec<_>>())
    .execute(&mut *tx)
    .await?;
    for p in &s.positions {
        let preview = s.previews.iter().find(|v| v.hotkey == p.hotkey && p.netuid == 0);
        sqlx::query(
            "INSERT INTO positions_latest (address, hotkey, netuid, amount, pool_tao, pool_alpha, value_tao, accrued, redeemable, claimed_total)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9,
                     CASE WHEN $3 = 0 THEN (SELECT sum(amount) FROM claims WHERE address = $1 AND hotkey = $2) END)
             ON CONFLICT (address, hotkey, netuid) DO UPDATE SET amount = EXCLUDED.amount, pool_tao = EXCLUDED.pool_tao,
               pool_alpha = EXCLUDED.pool_alpha, value_tao = EXCLUDED.value_tao, accrued = EXCLUDED.accrued,
               redeemable = EXCLUDED.redeemable, claimed_total = EXCLUDED.claimed_total",
        )
        .bind(address)
        .bind(p.hotkey.to_string())
        .bind(p.netuid as i32)
        .bind(tao(p.amount_rao))
        .bind(p.pool.map(|(t, _)| tao(t)))
        .bind(p.pool.map(|(_, a)| tao(a)))
        .bind(rao_to_tao(p.value_rao()))
        .bind(preview.map(|v| tao(v.accrued_rao)))
        .bind(preview.map(|v| tao(v.redeemable_rao)))
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Time of the newest hourly/daily snapshot for a wallet (ms), if any.
pub async fn last_periodic_snapshot_ms(pool: &PgPool, address: &str) -> Result<Option<u64>> {
    let t: Option<OffsetDateTime> = sqlx::query_scalar("SELECT max(ts) FROM snapshots WHERE address = $1 AND kind IN ('hourly', 'daily')")
        .bind(address)
        .fetch_one(pool)
        .await?;
    Ok(t.map(|t| (t.unix_timestamp_nanos() / 1_000_000) as u64))
}

/// Store one historical/periodic snapshot (wallet + per-position rows). Idempotent per (address, block).
pub async fn insert_snapshot(pool: &PgPool, address: &str, kind: &str, s: &WalletSnapshot) -> Result<()> {
    let mut tx = pool.begin().await?;
    let t = ts(s.timestamp_ms)?;
    let inserted = sqlx::query(
        "INSERT INTO snapshots (ts, address, block, kind, free, stake, claimable, redeemable, nonce)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) ON CONFLICT DO NOTHING",
    )
    .bind(t)
    .bind(address)
    .bind(s.block as i64)
    .bind(kind)
    .bind(rao_to_tao(s.free_rao))
    .bind(rao_to_tao(s.stake_rao()))
    .bind(s.claimable_rao.map(tao))
    .bind(s.redeemable_rao().map(tao))
    .bind(s.nonce as i64)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if inserted == 1 {
        insert_positions(&mut tx, address, t, s).await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn insert_positions(tx: &mut Transaction<'_, Postgres>, address: &str, t: OffsetDateTime, s: &WalletSnapshot) -> Result<()> {
    for p in &s.positions {
        let preview = s.previews.iter().find(|v| v.hotkey == p.hotkey && p.netuid == 0);
        let claimed = s.claimed_rao.iter().find(|(h, _)| *h == p.hotkey && p.netuid == 0).map(|(_, v)| *v);
        sqlx::query(
            "INSERT INTO position_snapshots (ts, address, block, hotkey, netuid, amount, value_tao, accrued, redeemable, basket_cum)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )
        .bind(t)
        .bind(address)
        .bind(s.block as i64)
        .bind(p.hotkey.to_string())
        .bind(p.netuid as i32)
        .bind(tao(p.amount_rao))
        .bind(rao_to_tao(p.value_rao()))
        .bind(preview.map(|v| tao(v.accrued_rao)))
        .bind(preview.map(|v| tao(v.redeemable_rao)))
        .bind(claimed.map(signed_tao))
        .execute(&mut **tx)
        .await?;
    }
    // A validator can hold claimed history without a current stake (fully unstaked): keep its cumulative too.
    for (hk, cum) in s.claimed_rao.iter().filter(|(h, _)| !s.positions.iter().any(|p| p.hotkey == *h && p.netuid == 0)) {
        sqlx::query(
            "INSERT INTO position_snapshots (ts, address, block, hotkey, netuid, amount, value_tao, basket_cum)
             VALUES ($1, $2, $3, $4, 0, 0, 0, $5)",
        )
        .bind(t)
        .bind(address)
        .bind(s.block as i64)
        .bind(hk.to_string())
        .bind(signed_tao(*cum))
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// Persist the events of one block for tracked wallets; claims also go to `claims`.
pub async fn insert_events(pool: &PgPool, block: u32, block_ts_ms: u64, events: &[WalletEvent]) -> Result<()> {
    if events.is_empty() {
        return Ok(());
    }
    let t = ts(block_ts_ms)?;
    let mut tx = pool.begin().await?;
    // One validator can emit several BasketClaimed events in a block (seen on finney): sum them.
    let mut claims: std::collections::BTreeMap<(String, String), u64> = Default::default();
    for e in events {
        let address = e.coldkey.to_string();
        let from = match &e.kind {
            EventKind::StakeMoved { from_hotkey, from_netuid, .. } => Some((from_hotkey.to_string(), *from_netuid as i32)),
            _ => None,
        };
        let (kind, hotkey, netuid, amount): (&str, Option<String>, Option<i32>, Option<u64>) = match &e.kind {
            EventKind::Claim { hotkey, tao_rao } => ("claim", Some(hotkey.to_string()), Some(0), Some(*tao_rao)),
            EventKind::RootClaimTotal { tao_rao } => ("root_claim_total", None, Some(0), *tao_rao),
            EventKind::StakeAdded { hotkey, netuid, tao_rao } => {
                ("stake_added", Some(hotkey.to_string()), Some(*netuid as i32), Some(*tao_rao))
            }
            EventKind::StakeRemoved { hotkey, netuid, tao_rao } => {
                ("stake_removed", Some(hotkey.to_string()), Some(*netuid as i32), Some(*tao_rao))
            }
            EventKind::StakeMoved { to_hotkey, to_netuid, tao_rao, .. } => {
                ("stake_moved", Some(to_hotkey.to_string()), Some(*to_netuid as i32), Some(*tao_rao))
            }
            EventKind::StakeTransferredOut { hotkey, netuid, tao_rao, .. } => {
                ("stake_transfer_out", Some(hotkey.to_string()), Some(*netuid as i32), Some(*tao_rao))
            }
            EventKind::StakeTransferredIn { hotkey, netuid, tao_rao, .. } => {
                ("stake_transfer_in", Some(hotkey.to_string()), Some(*netuid as i32), Some(*tao_rao))
            }
            EventKind::TransferIn { tao_rao, .. } => ("transfer_in", None, None, Some(*tao_rao)),
            EventKind::TransferOut { tao_rao, .. } => ("transfer_out", None, None, Some(*tao_rao)),
        };
        sqlx::query(
            "INSERT INTO events (block, idx, ts, address, kind, hotkey, netuid, amount, from_hotkey, from_netuid, source)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'event') ON CONFLICT DO NOTHING",
        )
        .bind(block as i64)
        .bind(e.index as i32)
        .bind(t)
        .bind(&address)
        .bind(kind)
        .bind(&hotkey)
        .bind(netuid)
        .bind(amount.map(tao))
        .bind(from.as_ref().map(|f| &f.0))
        .bind(from.as_ref().map(|f| f.1))
        .execute(&mut *tx)
        .await?;
        if let EventKind::Claim { hotkey, tao_rao } = &e.kind {
            *claims.entry((address, hotkey.to_string())).or_default() += tao_rao;
        }
    }
    for ((address, hotkey), rao) in claims {
        record_exact_claim(&mut tx, &address, &hotkey, block, t, rao).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Store an exactly-known claim and update the position's last-claim fields.
pub async fn record_exact_claim(
    tx: &mut Transaction<'_, Postgres>,
    address: &str,
    hotkey: &str,
    block: u32,
    t: OffsetDateTime,
    amount_rao: u64,
) -> Result<()> {
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM claims WHERE address = $1 AND hotkey = $2 AND block = $3)")
        .bind(address)
        .bind(hotkey)
        .bind(block as i64)
        .fetch_one(&mut **tx)
        .await?;
    if !exists {
        sqlx::query("INSERT INTO claims (block, ts, address, hotkey, amount, exact) VALUES ($1, $2, $3, $4, $5, true)")
            .bind(block as i64)
            .bind(t)
            .bind(address)
            .bind(hotkey)
            .bind(tao(amount_rao))
            .execute(&mut **tx)
            .await?;
    }
    sqlx::query(
        "UPDATE positions_latest SET last_claim_block = $3, last_claim_at = $4
         WHERE address = $1 AND hotkey = $2 AND netuid = 0 AND (last_claim_block IS NULL OR last_claim_block < $3)",
    )
    .bind(address)
    .bind(hotkey)
    .bind(block as i64)
    .bind(t)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

// ── backfill bookkeeping ───────────────────────────────────────────────────

pub struct Job {
    pub address: String,
    pub plan: String,
}

/// Jobs left `running` by a previous indexer process were interrupted: queue them again.
/// Call once at startup, before any worker takes a job (only one indexer runs at a time).
pub async fn requeue_interrupted(pool: &PgPool) -> Result<u64> {
    let n = sqlx::query("UPDATE backfill_jobs SET status = 'queued' WHERE status = 'running'").execute(pool).await?.rows_affected();
    sync_wallet_status(pool).await?;
    Ok(n)
}

/// Mirror job states onto wallets: a queued job reads as `pending` (syncing, 0 %), a running one
/// keeps its progress, a finished one its result.
pub async fn sync_wallet_status(pool: &PgPool) -> Result<()> {
    sqlx::query(
        "UPDATE wallets w SET history_status = CASE j.status WHEN 'queued' THEN 'pending' ELSE j.status END,
                history_progress = CASE j.status WHEN 'done' THEN 100 WHEN 'queued' THEN 0 ELSE w.history_progress END
         FROM backfill_jobs j
         WHERE j.address = w.address AND j.status IN ('queued', 'done', 'error')
           AND w.history_status IS DISTINCT FROM (CASE j.status WHEN 'queued' THEN 'pending' ELSE j.status END)",
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Put a job taken by a worker back in the queue (e.g. no archive reachable).
pub async fn requeue(pool: &PgPool, address: &str) -> Result<()> {
    sqlx::query("UPDATE backfill_jobs SET status = 'queued' WHERE address = $1 AND status = 'running'").bind(address).execute(pool).await?;
    sync_wallet_status(pool).await
}

/// Claim the next queued job. A `running` job belongs to a worker and is never handed out twice.
pub async fn next_job(pool: &PgPool) -> Result<Option<Job>> {
    // Jobs queued from elsewhere (a new wallet, by hand) show as pending rather than a stale state.
    sync_wallet_status(pool).await?;
    let row: Option<(String, String)> = sqlx::query_as(
        "UPDATE backfill_jobs SET status = 'running', updated_at = now()
         WHERE address = (SELECT address FROM backfill_jobs
                          WHERE status = 'queued'
                             -- an incomplete run (archive refused some points) retries hourly
                             OR (status = 'error' AND plan <> 'none' AND updated_at < now() - interval '1 hour')
                          ORDER BY status DESC, updated_at LIMIT 1 FOR UPDATE SKIP LOCKED)
         RETURNING address, plan",
    )
    .fetch_optional(pool)
    .await?;
    if let Some((address, _)) = &row {
        job_progress(pool, address, 0).await?;
        // Taken jobs restart from 0 %: write it even when `done` already read 0.
        sqlx::query("UPDATE wallets SET history_status = 'running', history_progress = 0 WHERE address = $1")
            .bind(address)
            .execute(pool)
            .await?;
    }
    Ok(row.map(|(address, plan)| Job { address, plan }))
}

/// Overall progress of a running job, in percent across all its passes (`done` of `total` = 100).
/// Writes and notifies only when the percentage changes.
pub async fn job_progress(pool: &PgPool, address: &str, pct: i32) -> Result<()> {
    let changed =
        sqlx::query("UPDATE backfill_jobs SET done = $2, total = 100, updated_at = now() WHERE address = $1 AND done IS DISTINCT FROM $2")
            .bind(address)
            .bind(pct)
            .execute(pool)
            .await?
            .rows_affected();
    if changed == 0 {
        return Ok(());
    }
    sqlx::query("UPDATE wallets SET history_status = 'running', history_progress = $2 WHERE address = $1")
        .bind(address)
        .bind(pct)
        .execute(pool)
        .await?;
    notify(pool, "backfill", &format!("{address}:{pct}")).await
}

pub async fn job_finished(pool: &PgPool, address: &str, error: Option<&str>) -> Result<()> {
    let status = if error.is_some() { "error" } else { "done" };
    sqlx::query("UPDATE backfill_jobs SET status = $2, last_error = $3, updated_at = now() WHERE address = $1")
        .bind(address)
        .bind(status)
        .bind(error)
        .execute(pool)
        .await?;
    sqlx::query("UPDATE wallets SET history_status = $2, history_progress = CASE WHEN $2 = 'done' THEN 100 ELSE history_progress END WHERE address = $1")
        .bind(address)
        .bind(status)
        .execute(pool)
        .await?;
    notify(pool, "backfill", &format!("{address}:{status}")).await
}

/// Blocks already stored for this wallet (so an interrupted job resumes).
pub async fn stored_blocks(pool: &PgPool, address: &str) -> Result<std::collections::HashSet<i64>> {
    Ok(sqlx::query_scalar::<_, i64>("SELECT block FROM snapshots WHERE address = $1")
        .bind(address)
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect())
}

/// Blocks whose events are already stored for this wallet.
pub async fn event_blocks(pool: &PgPool, address: &str) -> Result<std::collections::HashSet<i64>> {
    Ok(sqlx::query_scalar::<_, i64>(
        "SELECT block FROM events WHERE address = $1 AND source = 'event'
         UNION SELECT block FROM backfill_read WHERE address = $1",
    )
        .bind(address)
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect())
}

/// Per-hotkey cumulative-claimed history for a wallet, sorted by block.
pub async fn claimed_history(pool: &PgPool, address: &str) -> Result<Vec<(String, i64, OffsetDateTime, Decimal)>> {
    Ok(sqlx::query_as(
        "SELECT hotkey, block, ts, basket_cum FROM position_snapshots
         WHERE address = $1 AND netuid = 0 AND basket_cum IS NOT NULL ORDER BY hotkey, block",
    )
    .bind(address)
    .fetch_all(pool)
    .await?)
}

/// Every hotkey the wallet ever held stake on, in any stored snapshot.
pub async fn wallet_hotkeys(pool: &PgPool, address: &str) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar("SELECT DISTINCT hotkey FROM position_snapshots WHERE address = $1").bind(address).fetch_all(pool).await?)
}

/// Remember that `block` was read for the wallet, so later runs skip it even when it held
/// nothing to store (e.g. only a fee): re-reading old blocks' events is what archives throttle.
pub async fn mark_read(pool: &PgPool, address: &str, block: u32) -> Result<()> {
    sqlx::query("INSERT INTO backfill_read (address, block) VALUES ($1, $2) ON CONFLICT DO NOTHING")
        .bind(address)
        .bind(block as i64)
        .execute(pool)
        .await?;
    Ok(())
}

/// Blocks whose activity was already read off the state (pre-dTAO, pass 2b).
pub async fn derived_blocks(pool: &PgPool, address: &str) -> Result<Vec<i64>> {
    Ok(sqlx::query_scalar(
        "SELECT block FROM events WHERE address = $1 AND source = 'snapshot_diff'
         UNION SELECT block FROM backfill_read WHERE address = $1",
    )
        .bind(address)
        .fetch_all(pool)
        .await?)
}

/// A wallet action read off a state change rather than an event (pre-dTAO).
pub struct StateEvent {
    pub kind: &'static str,
    pub hotkey: Option<String>,
    pub rao: u64,
}

pub async fn insert_state_events(pool: &PgPool, address: &str, block: u32, ts_ms: u64, events: &[StateEvent]) -> Result<()> {
    let t = ts(ts_ms)?;
    for (i, e) in events.iter().enumerate() {
        sqlx::query(
            "INSERT INTO events (block, idx, ts, address, kind, hotkey, netuid, amount, source)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'snapshot_diff') ON CONFLICT DO NOTHING",
        )
        .bind(block as i64)
        .bind(i as i32)
        .bind(t)
        .bind(address)
        .bind(e.kind)
        .bind(&e.hotkey)
        .bind(e.hotkey.as_ref().map(|_| 0i32))
        .bind(tao(e.rao))
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// Root positions per stored snapshot: (hotkey, block) wherever the wallet held root stake.
pub async fn root_points(pool: &PgPool, address: &str) -> Result<Vec<(String, i64)>> {
    Ok(sqlx::query_as("SELECT DISTINCT hotkey, block FROM position_snapshots WHERE address = $1 AND netuid = 0 ORDER BY hotkey, block")
        .bind(address)
        .fetch_all(pool)
        .await?)
}

/// Time of a block whose `RootClaimed` event for the wallet carried no amount (pre-basket).
pub async fn unpriced_root_claim(pool: &PgPool, address: &str, block: u32) -> Result<Option<OffsetDateTime>> {
    Ok(sqlx::query_scalar(
        "SELECT ts FROM events WHERE address = $1 AND block = $2 AND kind = 'root_claim_total' AND amount IS NULL LIMIT 1",
    )
    .bind(address)
    .bind(block as i64)
    .fetch_optional(pool)
    .await?)
}

/// Store a claim whose amount was measured from the root stake it added.
pub async fn record_root_claim(pool: &PgPool, address: &str, hotkey: &str, block: u32, t: OffsetDateTime, rao: u64) -> Result<()> {
    let mut tx = pool.begin().await?;
    record_exact_claim(&mut tx, address, hotkey, block, t, rao).await?;
    tx.commit().await?;
    Ok(())
}

/// Per stored snapshot: block, nonce (`None` for rows stored before it was recorded) and free TAO.
pub async fn account_points(pool: &PgPool, address: &str) -> Result<Vec<(i64, Option<i64>, Decimal)>> {
    Ok(sqlx::query_as("SELECT DISTINCT ON (block) block, nonce, free FROM snapshots WHERE address = $1 ORDER BY block")
        .bind(address)
        .fetch_all(pool)
        .await?)
}

/// Record the nonce of an older snapshot row (read once, then reused by later runs).
pub async fn set_snapshot_nonce(pool: &PgPool, address: &str, block: u32, nonce: u32) -> Result<()> {
    sqlx::query("UPDATE snapshots SET nonce = $3 WHERE address = $1 AND block = $2 AND nonce IS NULL")
        .bind(address)
        .bind(block as i64)
        .bind(nonce as i64)
        .execute(pool)
        .await?;
    Ok(())
}

/// Oldest block the event search starts from, once the walk back reached dTAO.
pub async fn job_from_block(pool: &PgPool, address: &str) -> Result<Option<u32>> {
    let b: Option<i64> =
        sqlx::query_scalar("SELECT from_block FROM backfill_jobs WHERE address = $1").bind(address).fetch_optional(pool).await?.flatten();
    Ok(b.map(|b| b as u32))
}

pub async fn set_job_from_block(pool: &PgPool, address: &str, block: u32) -> Result<()> {
    sqlx::query("UPDATE backfill_jobs SET from_block = $2 WHERE address = $1").bind(address).bind(block as i64).execute(pool).await?;
    Ok(())
}
