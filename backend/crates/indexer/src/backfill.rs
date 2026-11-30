//! History backfill from archive nodes (with fallback). Each worker handles one wallet at a time.

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use sqlx::PgPool;
use taowatch_core::chain::{self, AccountState, Chain, SnapshotError, WalletSnapshot};
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::schedule::{Plan, backoff_secs, block_for_day, is_timeout, is_transient, plan_days, point_tolerance};
use crate::store;

/// Upper bound of the walk back; it really ends at dTAO launch (~650 days before 2026-11),
/// the first block whose stake layout reads as `PreDtao`.
const MAX_DAYS: u32 = 1500;
/// Tries per archive call (backoff caps at 60 s, so ~10 minutes in all).
const MAX_ATTEMPTS: u32 = 15;
/// A point whose calls keep timing out is skipped after this many tries.
const MAX_TIMEOUTS: u32 = 3;
/// An endpoint that rate-limits or errors is left alone this long while others take the load.
const COOLDOWN: Duration = Duration::from_secs(30);
/// Pause between archive points to stay under the archive's rate limit.
const PAUSE: Duration = Duration::from_millis(800);

pub async fn run(pool: PgPool, archive_url: String, workers: usize) -> Result<()> {
    let requeued = store::requeue_interrupted(&pool).await?;
    if requeued > 0 {
        info!(n = requeued, "resuming interrupted backfill jobs");
    }
    let archives = std::sync::Arc::new(Archives::new(&archive_url));
    info!(endpoints = archives.urls.len(), "archive endpoints (fallback in this order)");
    let mut set = tokio::task::JoinSet::new();
    for w in 0..workers.max(1) {
        let (pool, archives) = (pool.clone(), archives.clone());
        set.spawn(async move {
            loop {
                match store::next_job(&pool).await {
                    Ok(Some(job)) => {
                        if let Err(e) = archives.get().await {
                            warn!(worker = w, error = %e, "archive unreachable");
                            let _ = store::set_archive_ok(&pool, false).await;
                            let _ = store::requeue(&pool, &job.address).await;
                            tokio::time::sleep(Duration::from_secs(30)).await;
                            continue;
                        }
                        let _ = store::set_archive_ok(&pool, true).await;
                        info!(worker = w, address = %job.address, plan = %job.plan, "backfill started");
                        let res = process(&pool, &archives, &job).await;
                        let err = res.as_ref().err().map(|e| e.to_string());
                        if let Some(e) = &err {
                            warn!(address = %job.address, error = %e, "backfill failed");
                        }
                        let _ = store::job_finished(&pool, &job.address, err.as_deref()).await;
                    }
                    Ok(None) => tokio::time::sleep(Duration::from_secs(10)).await,
                    Err(e) => {
                        warn!(error = %e, "job queue error");
                        tokio::time::sleep(Duration::from_secs(10)).await;
                    }
                }
            }
        });
    }
    // Workers loop forever; reaching here means one of them panicked.
    if let Some(Err(e)) = set.join_next().await {
        return Err(e.into());
    }
    anyhow::bail!("backfill workers stopped")
}

/// Retry an archive call on transient errors (rate limit, timeouts), failing over between
/// endpoints: `retry!(archives, |chain| chain.head())`. A macro, not a function taking an async
/// closure, so the worker future stays `Send`.
macro_rules! retry {
    ($archives:expr, |$chain:ident| $call:expr) => {{
        let archives: &Archives = $archives;
        let mut attempt = 0u32;
        loop {
            let res = match archives.get().await {
                Ok((i, chain)) => {
                    let $chain = &chain;
                    $call.await.map_err(|e| (Some(i), anyhow::Error::from(e)))
                }
                Err(e) => Err((None, e)),
            };
            match res {
                Ok(v) => break Ok::<_, anyhow::Error>(v),
                Err((i, e)) if attempt < MAX_ATTEMPTS && (i.is_none() || is_transient(&format!("{e:#}"))) => {
                    if let Some(i) = i {
                        archives.dropped(i, &e).await;
                        archives.fail_over(i);
                    }
                    let wait = archives.wait(attempt);
                    warn!(attempt, wait = wait.as_secs(), error = %format!("{e:#}"), "archive busy, retrying");
                    tokio::time::sleep(wait).await;
                    attempt += 1;
                }
                Err((_, e)) => break Err(e),
            }
        }
    }};
}

/// Archive endpoints (`SUBTENSOR_ARCHIVE_WS`, comma-separated). Calls are spread over them in
/// turn, so each one's rate limit only sees part of the load; one that rate-limits or errors
/// cools down for a while and the others carry on.
pub struct Archives {
    urls: Vec<String>,
    /// Open connection per endpoint; `None` until first use or after it dropped.
    chains: Vec<Mutex<Option<Chain>>>,
    next: AtomicUsize,
    /// Per endpoint: cooling down until this many ms after `epoch`.
    cool_until: Vec<AtomicU64>,
    epoch: Instant,
}

impl Archives {
    pub fn new(list: &str) -> Self {
        let urls: Vec<String> = list.split(',').map(str::trim).filter(|u| !u.is_empty()).map(str::to_owned).collect();
        let chains = urls.iter().map(|_| Mutex::new(None)).collect();
        let cool_until = urls.iter().map(|_| AtomicU64::new(0)).collect();
        Self { urls, chains, next: AtomicUsize::new(0), cool_until, epoch: Instant::now() }
    }

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    /// Next endpoint in turn that is not cooling down; if all are, the one that recovers first.
    fn pick(&self) -> usize {
        let n = self.urls.len();
        let start = self.next.fetch_add(1, Ordering::Relaxed);
        let now = self.now_ms();
        (0..n)
            .map(|k| (start + k) % n)
            .find(|&i| self.cool_until[i].load(Ordering::Relaxed) <= now)
            .unwrap_or_else(|| (0..n).min_by_key(|&i| self.cool_until[i].load(Ordering::Relaxed)).unwrap_or(0))
    }

    /// An endpoint for the next call (connecting on first use). A connect error cools it down.
    async fn get(&self) -> Result<(usize, Chain)> {
        anyhow::ensure!(!self.urls.is_empty(), "SUBTENSOR_ARCHIVE_WS is empty");
        let i = self.pick();
        let mut slot = self.chains[i].lock().await;
        if let Some(c) = slot.as_ref() {
            return Ok((i, c.clone()));
        }
        match Chain::connect(&self.urls[i]).await {
            Ok(c) => {
                *slot = Some(c.clone());
                Ok((i, c))
            }
            Err(e) => {
                drop(slot);
                self.fail_over(i);
                Err(e.context(format!("connect {}", crate::redact(&self.urls[i]))))
            }
        }
    }

    /// A dropped WebSocket never recovers ("restart required"): forget it so the next call
    /// reconnects instead of failing on the dead one until the job gives up.
    async fn dropped(&self, i: usize, e: &anyhow::Error) {
        if is_dead_connection(&format!("{e:#}")) && self.chains[i].lock().await.take().is_some() {
            warn!(endpoint = %crate::redact(&self.urls[i]), "archive connection lost, reconnecting");
        }
    }

    /// Endpoint `i` failed: leave it alone for `COOLDOWN` (only matters with more than one).
    fn fail_over(&self, i: usize) {
        if self.urls.len() > 1 {
            let until = self.now_ms() + COOLDOWN.as_millis() as u64;
            if self.cool_until[i].swap(until, Ordering::Relaxed) <= self.now_ms() {
                info!(endpoint = %crate::redact(&self.urls[i]), secs = COOLDOWN.as_secs(), "archive endpoint cooling down");
            }
        }
    }

    /// Wait before the next try: short while other endpoints are left to try, then exponential.
    fn wait(&self, attempt: u32) -> Duration {
        let n = self.urls.len().max(1) as u32;
        if !(attempt + 1).is_multiple_of(n) { Duration::from_secs(1) } else { Duration::from_secs(backoff_secs(attempt / n)) }
    }
}

fn is_dead_connection(err: &str) -> bool {
    let e = err.to_ascii_lowercase();
    e.contains("restart required") || e.contains("background task closed") || e.contains("connection closed")
}

/// Overall progress (%) where each pass starts: snapshots, account changes, basket claims,
/// pre-basket root claims; the job reports 100 only when it ends.
const STAGES: [i32; 5] = [0, 40, 70, 75, 99];

/// Progress `done` of `total` through pass `i` (0-based), as an overall percentage.
fn stage(i: usize, done: i32, total: i32) -> i32 {
    let (from, to) = (STAGES[i], STAGES[i + 1]);
    if total <= 0 { from } else { from + (to - from) * done.clamp(0, total) / total }
}

/// Retry transient archive errors, failing over between endpoints; `Ok(None)` = pre-dTAO block.
async fn snapshot_with_retry(archives: &Archives, block: u32, key: &chain::AccountId32, basket: bool) -> Result<Option<WalletSnapshot>> {
    let mut timeouts = 0;
    let max_timeouts = MAX_TIMEOUTS * archives.urls.len().max(1) as u32;
    for attempt in 0..MAX_ATTEMPTS {
        let (i, chain) = match archives.get().await {
            Ok(c) => c,
            Err(e) => {
                warn!(block, attempt, error = %format!("{e:#}"), "archive unreachable");
                tokio::time::sleep(archives.wait(attempt)).await;
                continue;
            }
        };
        match chain.snapshot_at(block, key, basket).await {
            Ok(s) => return Ok(Some(s)),
            Err(SnapshotError::PreDtao) => return Ok(None),
            Err(SnapshotError::Other(e)) if is_transient(&format!("{e:#}")) => {
                archives.dropped(i, &e).await;
                if is_timeout(&format!("{e:#}")) {
                    timeouts += 1;
                    if timeouts >= max_timeouts {
                        anyhow::bail!("block {block}: archive timed out {timeouts} times: {e:#}");
                    }
                }
                archives.fail_over(i);
                let wait = archives.wait(attempt);
                warn!(block, attempt, wait = wait.as_secs(), error = %format!("{e:#}"), "archive busy, retrying");
                tokio::time::sleep(wait).await;
            }
            Err(SnapshotError::Other(e)) => return Err(e),
        }
    }
    anyhow::bail!("gave up on block {block} after {MAX_ATTEMPTS} attempts")
}

/// One wallet, back to when it first existed, in passes that each read only what changed:
/// 1. snapshots at the plan's points (daily, then weekly), for the value history; before dTAO
///    launch they are read from raw storage (TAO staked per hotkey, free balance);
/// 2. events at every block where the coldkey's account changed (nonce or free balance), found
///    by bisecting between those snapshots: stakes, unstakes, moves, transfers, manual claims
///    (before dTAO, read off the state change instead, since those events lack the coldkey);
/// 3. claims nobody signed in the basket era: `BasketClaimed` changes pass 2 does not explain;
/// 4. automatic root claims before the basket (old runtimes): root share changes, priced from
///    the root stake they added since their event has no amount.
///
/// Points the archive refused are left out and the job ends in `error`; it is retried later and
/// only the missing points are read again.
async fn process(pool: &PgPool, archives: &Archives, job: &store::Job) -> Result<()> {
    let plan = Plan::parse(&job.plan, MAX_DAYS).unwrap_or(Plan::Short);
    let key = chain::parse_address(&job.address)?;
    let head = retry!(archives, |c| c.head())?;
    let days = plan_days(plan);
    let total = days.len() as i32;
    let stored = store::stored_blocks(pool, &job.address).await?;
    let mut floor = store::job_from_block(pool, &job.address).await?;

    let (mut done, mut skipped) = (0, 0u32);
    // A block found to be before dTAO this run.
    let mut pre = None;
    // Points go newest first; once a block has no basket runtime, older ones do not either.
    let mut basket = true;
    for d in days {
        done += 1;
        let Some(block) = block_for_day(head, d) else { break };
        if floor.is_some_and(|f| block <= f) {
            break; // before dTAO, found on an earlier run
        }
        // Resume support: skip points already covered by an earlier run.
        let near = point_tolerance(d) as i64;
        if stored.iter().any(|b| (b - block as i64).abs() < near) {
            continue;
        }
        match snapshot_with_retry(archives, block, &key, basket).await {
            Ok(Some(s)) => {
                basket &= s.claimable_rao.is_some();
                store::insert_snapshot(pool, &job.address, "backfill", &s).await?;
            }
            Ok(None) => {
                pre = Some(block);
                break;
            }
            // A pre-dTAO block can fail ("Internal error") instead of reading as pre-dTAO.
            Err(_) if matches!(retry!(archives, |c| c.is_dtao_at(block)), Ok(false)) => {
                pre = Some(block);
                break;
            }
            Err(e) => {
                warn!(address = %job.address, days_back = d, error = %format!("{e:#}"), "point skipped, retried on the next run");
                skipped += 1;
            }
        }
        store::job_progress(pool, &job.address, stage(0, done, total)).await?;
        tokio::time::sleep(PAUSE).await;
    }
    store::job_progress(pool, &job.address, STAGES[1]).await?;
    if let Some(p) = pre.or(floor) {
        floor = Some(match dtao_floor(pool, archives, &job.address, &key, p, head).await {
            Ok(f) => f,
            // Searching from the cruder bound still finds every event, it just reads more.
            Err(e) => {
                warn!(address = %job.address, error = %format!("{e:#}"), "dTAO launch not located, starting from an earlier block");
                store::set_job_from_block(pool, &job.address, p).await?;
                p
            }
        });
    }

    if let Some(f) = floor {
        skipped += pre_dtao_history(pool, archives, &job.address, &key, head, f, &plan_days(plan), &stored).await?;
    }

    if let Some(f) = floor {
        derive_pre_dtao_events(pool, archives, &job.address, &key, f).await?;
    }
    let read = derive_events(pool, archives, &job.address, &key, head, floor).await?;
    store::job_progress(pool, &job.address, STAGES[2]).await?;
    let read = derive_claims(pool, archives, &job.address, &key, &read).await?;
    store::job_progress(pool, &job.address, STAGES[3]).await?;
    derive_root_claims(pool, archives, &job.address, &key, read, floor).await?;
    if skipped > 0 {
        anyhow::bail!("{skipped} history points unreadable on the archive now; retrying later");
    }
    info!(address = %job.address, "backfill done");
    Ok(())
}

/// The last block before dTAO launch, given `pre`, a block known to be before it. Bisected with
/// cheap storage reads between `pre` and the oldest stored snapshot, so the event search starts
/// at launch rather than up to a week before; stored as the job's `from_block`, together with a
/// snapshot at the launch block itself. Already exact (one read) on later runs.
async fn dtao_floor(pool: &PgPool, archives: &Archives, address: &str, key: &chain::AccountId32, pre: u32, head: u32) -> Result<u32> {
    if retry!(archives, |c| c.is_dtao_at(pre + 1))? {
        store::set_job_from_block(pool, address, pre).await?;
        return Ok(pre);
    }
    let mut hi = store::stored_blocks(pool, address).await?.into_iter().map(|b| b as u32).filter(|b| *b > pre).min().unwrap_or(head);
    let mut lo = pre;
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if retry!(archives, |c| c.is_dtao_at(mid))? { hi = mid } else { lo = mid }
    }
    info!(%address, launch = hi, "reached dTAO launch, history complete");
    store::set_job_from_block(pool, address, lo).await?;
    match snapshot_with_retry(archives, hi, key, false).await {
        Ok(Some(s)) => store::insert_snapshot(pool, address, "backfill", &s).await?,
        Ok(None) => {}
        Err(e) => warn!(%address, block = hi, error = %format!("{e:#}"), "launch snapshot unreadable"),
    }
    Ok(lo)
}

/// Below this (0.01 TAO) a free-balance change in a signed block is its fee, not a transfer.
const DUST_RAO: i128 = 10_000_000;

/// Pass 1b: weekly points before dTAO launch, newest first from the last pre-dTAO block, until
/// the wallet did not exist yet (no nonce, balance or stake). Raw reads only: cheap, unthrottled.
/// Returns how many points the archive refused (retried on the next run).
#[allow(clippy::too_many_arguments)]
async fn pre_dtao_history(
    pool: &PgPool,
    archives: &Archives,
    address: &str,
    key: &chain::AccountId32,
    head: u32,
    floor: u32,
    days: &[u32],
    stored: &std::collections::HashSet<i64>,
) -> Result<u32> {
    let mut known = Vec::new();
    for hk in store::wallet_hotkeys(pool, address).await? {
        known.push(chain::parse_address(&hk)?);
    }
    let mut points = vec![(floor, 0i64)];
    points.extend(days.iter().filter_map(|d| block_for_day(head, *d).filter(|b| *b < floor).map(|b| (b, point_tolerance(*d) as i64))));
    let (mut taken, mut skipped) = (0usize, 0u32);
    for (block, near) in points {
        if stored.iter().any(|b| (b - block as i64).abs() < near.max(1)) {
            continue;
        }
        match retry!(archives, |c| c.pre_dtao_snapshot_at(block, key, &known)) {
            Ok((s, total)) => {
                if s.nonce == 0 && s.free_rao == 0 && total == 0 {
                    // Kept as an empty point: the wallet's first transfer and stake are found
                    // between it and the next one, and later runs stop here after one read.
                    store::insert_snapshot(pool, address, "backfill", &s).await?;
                    info!(%address, block, "before the wallet existed, pre-dTAO history complete");
                    break;
                }
                if s.stake_rao() < total as u128 {
                    warn!(%address, block, total, found = %s.stake_rao(), "stake on a hotkey not found");
                }
                for p in &s.positions {
                    if !known.iter().any(|k| k.0 == p.hotkey.0) {
                        known.push(p.hotkey);
                    }
                }
                store::insert_snapshot(pool, address, "backfill", &s).await?;
                taken += 1;
            }
            Err(e) => {
                warn!(%address, block, error = %format!("{e:#}"), "pre-dTAO point skipped, retried on the next run");
                skipped += 1;
            }
        }
        tokio::time::sleep(PAUSE / 4).await;
    }
    info!(%address, points = taken, skipped, "pre-dTAO history backfilled");
    Ok(skipped)
}

/// Pass 2b: the wallet's activity before dTAO, at every block where its account changed (found
/// as in pass 2). Stake events of that era name only the hotkey, so each block is read off the
/// state instead: per hotkey, the stake just before and at it, and the free balance. In a block
/// the wallet signed, a stake change is a stake / unstake and the rest of the free-balance change
/// (beyond the fee) a transfer; an unsigned rise of the free balance is a transfer in. Stored with
/// source `snapshot_diff`.
async fn derive_pre_dtao_events(pool: &PgPool, archives: &Archives, address: &str, key: &chain::AccountId32, floor: u32) -> Result<()> {
    let mut hotkeys = Vec::new();
    for hk in store::wallet_hotkeys(pool, address).await? {
        hotkeys.push(chain::parse_address(&hk)?);
    }
    let done: HashSet<u32> = store::derived_blocks(pool, address).await?.into_iter().map(|b| b as u32).collect();
    let mut points = Vec::new();
    for (block, nonce, free) in store::account_points(pool, address).await? {
        let (block, Some(nonce)) = (block as u32, nonce) else { continue };
        if block <= floor {
            points.push((
                block,
                AccountState { nonce: nonce as u32, free_rao: (free * Decimal::from(1_000_000_000u64)).to_u128().unwrap_or(0) },
            ));
        }
    }
    let (mut changed, mut stored, mut failed) = (0usize, 0usize, 0usize);
    for w in points.windows(2) {
        let ((lo, s_lo), (hi, s_hi)) = (w[0], w[1]);
        if s_lo == s_hi {
            continue;
        }
        let blocks = match retry!(archives, |c| c.account_change_blocks(key, lo, s_lo, hi, s_hi)) {
            Ok(b) => b,
            Err(e) => {
                warn!(%address, from = lo, to = hi, error = %format!("{e:#}"), "account changes unreadable, stretch skipped");
                failed += 1;
                continue;
            }
        };
        for b in blocks {
            changed += 1;
            if done.contains(&b) {
                continue;
            }
            match retry!(archives, |c| state_events(c, b, key, &hotkeys)) {
                Ok((ts_ms, events)) => {
                    stored += events.len();
                    store::insert_state_events(pool, address, b, ts_ms, &events).await?;
                    store::mark_read(pool, address, b).await?;
                }
                Err(e) => {
                    warn!(%address, block = b, error = %format!("{e:#}"), "pre-dTAO change unreadable, skipped");
                    failed += 1;
                }
            }
        }
        tokio::time::sleep(PAUSE / 4).await;
    }
    info!(%address, changed_blocks = changed, events = stored, unreadable = failed, "pre-dTAO activity backfilled");
    Ok(())
}

/// What the wallet did in `block`, from the state just before and at it (see pass 2b).
async fn state_events(
    c: &Chain,
    block: u32,
    key: &chain::AccountId32,
    hotkeys: &[chain::AccountId32],
) -> Result<(u64, Vec<store::StateEvent>)> {
    let (before, after) = (c.account_at(block - 1, key).await?, c.account_at(block, key).await?);
    let ts_ms = c.timestamp_at(block).await?;
    let signed = after.nonce > before.nonce;
    let mut out = Vec::new();
    let mut staked: i128 = 0;
    if signed {
        for hk in hotkeys {
            let d = c.pre_dtao_stake_at(block, hk, key).await? as i128 - c.pre_dtao_stake_at(block - 1, hk, key).await? as i128;
            if d != 0 {
                staked += d;
                let kind = if d > 0 { "stake_added" } else { "stake_removed" };
                out.push(store::StateEvent { kind, hotkey: Some(hk.to_string()), rao: d.unsigned_abs() as u64 });
            }
        }
    }
    // Free-balance change not explained by stake moving in or out of it.
    let rest = after.free_rao as i128 - before.free_rao as i128 + staked;
    if rest > DUST_RAO || (!signed && rest > 0) {
        out.push(store::StateEvent { kind: "transfer_in", hotkey: None, rao: rest as u64 });
    } else if signed && rest < -DUST_RAO {
        out.push(store::StateEvent { kind: "transfer_out", hotkey: None, rao: rest.unsigned_abs() as u64 });
    }
    Ok((ts_ms, out))
}

/// Read and store the wallet's events in `block`; `false` if the block cannot be decoded (an
/// old runtime with a different event layout), which is logged and skipped.
async fn read_events(pool: &PgPool, archives: &Archives, address: &str, key: &chain::AccountId32, block: u32) -> Result<(bool, usize)> {
    let wallet = HashSet::from([key.0]);
    match retry!(archives, |c| c.wallet_events(block, &wallet)) {
        Ok((ts_ms, events)) => {
            store::insert_events(pool, block, ts_ms, &events).await?;
            store::mark_read(pool, address, block).await?;
            Ok((true, events.len()))
        }
        Err(e) => {
            warn!(%address, block, error = %format!("{e:#}"), "events unreadable, skipped");
            Ok((false, 0))
        }
    }
}

/// Pass 2: every block in (floor, head] where the coldkey's account changed, and its events.
///
/// Stake, unstake, move, transfer out and manual claims are signed by the coldkey, so its nonce
/// goes up; a transfer in changes its free balance. Each stored snapshot already has both (older
/// rows get the nonce read once), so stretches where neither changed cost nothing; the others
/// are bisected with cheap storage reads. Returns every block whose events were looked at.
async fn derive_events(
    pool: &PgPool,
    archives: &Archives,
    address: &str,
    key: &chain::AccountId32,
    head: u32,
    floor: Option<u32>,
) -> Result<HashSet<u32>> {
    let mut points: Vec<(u32, Option<AccountState>)> = Vec::new();
    for (block, nonce, free) in store::account_points(pool, address).await? {
        let block = block as u32;
        if block >= head || floor.is_some_and(|f| block <= f) {
            continue;
        }
        let state =
            nonce.map(|n| AccountState { nonce: n as u32, free_rao: (free * Decimal::from(1_000_000_000u64)).to_u128().unwrap_or(0) });
        points.push((block, state));
    }
    if let Some(f) = floor {
        points.insert(0, (f, None));
    }
    points.push((head, None));

    let known: HashSet<u32> = store::event_blocks(pool, address).await?.into_iter().map(|b| b as u32).collect();
    let mut read = known.clone();
    let (mut changed, mut stored, mut failed) = (0usize, 0usize, 0usize);
    let mut prev: Option<(u32, AccountState)> = None;
    let n = points.len() as i32;
    for (i, (at, state)) in points.into_iter().enumerate() {
        store::job_progress(pool, address, stage(1, i as i32, n)).await?;
        let state = match state {
            Some(s) => s,
            None => match retry!(archives, |c| c.account_at(at, key)) {
                Ok(s) => {
                    if Some(at) != floor && at != head {
                        store::set_snapshot_nonce(pool, address, at, s.nonce).await?;
                    }
                    s
                }
                // An archive failure costs one stretch, not the whole job.
                Err(e) => {
                    warn!(%address, block = at, error = %format!("{e:#}"), "account unreadable, stretch skipped");
                    failed += 1;
                    prev = None;
                    continue;
                }
            },
        };
        if let Some((from, s_from)) = prev
            && s_from != state
        {
            match retry!(archives, |c| c.account_change_blocks(key, from, s_from, at, state)) {
                Ok(blocks) => {
                    changed += blocks.len();
                    for block in blocks {
                        if read.insert(block) {
                            let (ok, n) = read_events(pool, archives, address, key, block).await?;
                            stored += n;
                            failed += usize::from(!ok);
                        }
                    }
                }
                Err(e) => {
                    warn!(%address, from, to = at, error = %format!("{e:#}"), "account changes unreadable, stretch skipped");
                    failed += 1;
                }
            }
            tokio::time::sleep(PAUSE / 4).await;
        }
        prev = Some((at, state));
    }
    info!(%address, changed_blocks = changed, events = stored, unreadable = failed, "wallet events backfilled");
    Ok(read)
}

/// Pass 3: claims nobody signed (automatic root claims).
///
/// `BasketClaimed(hotkey, coldkey)` moves on every claim and stake change. Per stretch between
/// snapshots where it moved, the blocks whose events were already read (pass 2) are bracketed
/// with two reads each; only a sub-stretch that still changed is bisected, and the blocks found
/// there have their events read (a claim is stored only from its event, with its real amount).
async fn derive_claims(
    pool: &PgPool,
    archives: &Archives,
    address: &str,
    key: &chain::AccountId32,
    read: &HashSet<u32>,
) -> Result<HashSet<u32>> {
    let mut by_hotkey: BTreeMap<String, Vec<(u32, i64)>> = BTreeMap::new();
    for (hk, block, _, cum) in store::claimed_history(pool, address).await? {
        let rao = (cum * Decimal::from(1_000_000_000u64)).to_i64().unwrap_or(0);
        by_hotkey.entry(hk).or_default().push((block as u32, rao));
    }
    let mut read = read.clone();
    let (mut probes, mut found) = (0usize, 0usize);
    for (hk, pts) in &by_hotkey {
        let hotkey = chain::parse_address(hk)?;
        for w in pts.windows(2) {
            let ((lo, v_lo), (hi, v_hi)) = (w[0], w[1]);
            if v_lo == v_hi {
                continue;
            }
            // Sub-stretches between the already-read blocks: (lo, k1-1], (k1, k2-1], … (kn, hi].
            let mut inside: Vec<u32> = read.iter().copied().filter(|b| *b > lo && *b <= hi).collect();
            inside.sort_unstable();
            let mut stretches = Vec::new();
            let mut start = (lo, v_lo);
            let mut ok = true;
            for k in inside {
                let before = if k - 1 == start.0 { Ok(start.1) } else { retry!(archives, |c| c.basket_claimed_at(k - 1, &hotkey, key)) };
                let at_k = retry!(archives, |c| c.basket_claimed_at(k, &hotkey, key));
                probes += 2;
                match (before, at_k) {
                    (Ok(b), Ok(a)) => {
                        stretches.push((start, (k - 1, b)));
                        start = (k, a);
                    }
                    (Err(e), _) | (_, Err(e)) => {
                        warn!(%address, block = k, error = %format!("{e:#}"), "basket unreadable, stretch skipped");
                        ok = false;
                        break;
                    }
                }
            }
            if !ok {
                continue;
            }
            stretches.push((start, (hi, v_hi)));
            for ((a, va), (b, vb)) in stretches {
                if va == vb || b <= a {
                    continue;
                }
                match retry!(archives, |c| c.basket_change_blocks(&hotkey, key, a, va, b, vb)) {
                    Ok(blocks) => {
                        for block in blocks {
                            if read.insert(block) {
                                let (_, n) = read_events(pool, archives, address, key, block).await?;
                                found += n;
                            }
                        }
                    }
                    Err(e) => warn!(%address, from = a, to = b, error = %format!("{e:#}"), "basket changes unreadable, stretch skipped"),
                }
                tokio::time::sleep(PAUSE / 4).await;
            }
        }
    }
    info!(%address, bracket_reads = probes, events = found, "unsigned claims checked");
    Ok(read)
}

/// Pass 4: root claims of the runtimes before the basket, automatic ones included.
///
/// The chain claimed root dividends for each staker every few days, swapped them to TAO and
/// staked that on root, with an event that names only the coldkey. Per hotkey, the stretches
/// between stored snapshots (up to the first basket snapshot) where the wallet's root shares
/// changed are bisected with cheap raw reads; a block found there that the wallet did not sign
/// (or that pass 2 saw a `RootClaimed` in) is a claim, worth the root stake it added (read just
/// before and at it).
/// Stretches where the shares did not move cost one read per end.
async fn derive_root_claims(
    pool: &PgPool,
    archives: &Archives,
    address: &str,
    key: &chain::AccountId32,
    read: HashSet<u32>,
    floor: Option<u32>,
) -> Result<()> {
    let basket_start = store::claimed_history(pool, address).await?.iter().map(|r| r.1 as u32).min();
    let mut blocks: Vec<u32> = store::stored_blocks(pool, address).await?.into_iter().map(|b| b as u32).collect();
    blocks.retain(|b| floor.is_none_or(|f| *b > f) && basket_start.is_none_or(|s| *b <= s));
    blocks.sort_unstable();
    let mut held: BTreeMap<String, HashSet<u32>> = BTreeMap::new();
    for (hk, b) in store::root_points(pool, address).await? {
        held.entry(hk).or_default().insert(b as u32);
    }
    let (mut probes, mut claims, mut failed) = (0usize, 0usize, 0usize);
    let (steps, mut step) = ((held.len() * blocks.len().saturating_sub(1)) as i32, 0i32);
    for (hk, at) in &held {
        let hotkey = chain::parse_address(hk)?;
        let mut shares: BTreeMap<u32, chain::PoolValue> = BTreeMap::new();
        for w in blocks.windows(2) {
            store::job_progress(pool, address, stage(3, step, steps)).await?;
            step += 1;
            let (lo, hi) = (w[0], w[1]);
            if !at.contains(&lo) && !at.contains(&hi) {
                continue;
            }
            let mut ends = [chain::PoolValue::ZERO; 2];
            let mut ok = true;
            for (i, b) in [lo, hi].into_iter().enumerate() {
                if let Some(v) = shares.get(&b) {
                    ends[i] = *v;
                    continue;
                }
                probes += 1;
                match retry!(archives, |c| c.root_shares_at(b, &hotkey, key)) {
                    Ok(v) => {
                        shares.insert(b, v);
                        ends[i] = v;
                    }
                    Err(e) => {
                        warn!(%address, block = b, error = %format!("{e:#}"), "root shares unreadable, stretch skipped");
                        ok = false;
                    }
                }
            }
            if !ok || ends[0] == ends[1] {
                failed += usize::from(!ok);
                continue;
            }
            let changes = match retry!(archives, |c| c.root_share_change_blocks(&hotkey, key, lo, ends[0], hi, ends[1])) {
                Ok(v) => v,
                Err(e) => {
                    warn!(%address, from = lo, to = hi, error = %format!("{e:#}"), "root share changes unreadable, stretch skipped");
                    failed += 1;
                    continue;
                }
            };
            for b in changes {
                // Pass 2 read the events of every block the wallet signed (or got TAO in): there a
                // claim shows as a `RootClaimed` without amount. Any other share change nobody
                // signed is an automatic claim; its events are not read, since old blocks' event
                // decoding is what the archive throttles hardest. Its time is one raw read.
                let t = if read.contains(&b) {
                    match store::unpriced_root_claim(pool, address, b).await? {
                        Some(t) => t,
                        None => continue,
                    }
                } else {
                    match retry!(archives, |c| c.timestamp_at(b)) {
                        Ok(ms) => store::ts(ms)?,
                        Err(e) => {
                            warn!(%address, block = b, error = %format!("{e:#}"), "block time unreadable, claim skipped");
                            failed += 1;
                            continue;
                        }
                    }
                };
                match (retry!(archives, |c| c.root_stake_at(b - 1, &hotkey, key)), retry!(archives, |c| c.root_stake_at(b, &hotkey, key))) {
                    (Ok(before), Ok(after)) if after > before => {
                        store::record_root_claim(pool, address, hk, b, t, after - before).await?;
                        claims += 1;
                    }
                    (Ok(_), Ok(_)) => {}
                    (Err(e), _) | (_, Err(e)) => {
                        warn!(%address, block = b, error = %format!("{e:#}"), "root claim amount unreadable, skipped");
                        failed += 1;
                    }
                }
            }
            tokio::time::sleep(PAUSE / 4).await;
        }
    }
    info!(%address, share_reads = probes, claims, unreadable = failed, "pre-basket root claims checked");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stages_cover_the_whole_run() {
        assert_eq!(stage(0, 0, 318), 0);
        assert_eq!(stage(0, 318, 318), 40);
        assert_eq!(stage(1, 5, 10), 55);
        assert_eq!(stage(3, 0, 0), 75);
        assert_eq!(stage(3, 7, 7), 99);
    }

    #[test]
    fn archives_round_robin_and_cool_down() {
        let a = Archives::new(" wss://a , wss://b,,wss://c ");
        assert_eq!(a.urls, ["wss://a", "wss://b", "wss://c"]);
        assert_eq!([a.pick(), a.pick(), a.pick(), a.pick()], [0, 1, 2, 0]);
        a.fail_over(1);
        assert_eq!([a.pick(), a.pick(), a.pick()], [2, 2, 0]); // 1 is cooling down: its turn goes to 2
        // All cooling: the one that recovers first (set directly: fail_over calls land in the same ms).
        let soon = a.now_ms() + 60_000;
        a.cool_until[0].store(soon + 2, Ordering::Relaxed);
        a.cool_until[1].store(soon, Ordering::Relaxed);
        a.cool_until[2].store(soon + 1, Ordering::Relaxed);
        assert_eq!(a.pick(), 1);
        // Try the other endpoints quickly, back off once all were tried.
        assert_eq!(a.wait(0), Duration::from_secs(1));
        assert_eq!(a.wait(1), Duration::from_secs(1));
        assert_eq!(a.wait(2), Duration::from_secs(backoff_secs(0)));
        let one = Archives::new("wss://a");
        one.fail_over(0);
        assert_eq!(one.pick(), 0);
        assert_eq!(one.wait(0), Duration::from_secs(backoff_secs(0)));
    }
}
