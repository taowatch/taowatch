//! Subtensor chain client.
//!
//! Verified against finney mainnet (November 2026):
//! - subxt 0.51 defaults to the `chainHead_v1` RPCs, which Subtensor nodes reject
//!   with "Method not found" → we always use [`LegacyBackend`].
//! - Stake comes from `StakeInfoRuntimeApi` (storage `AlphaV2` holds pool *shares*).
//! - Claimable comes from `BetaBasketRuntimeApi` (root claim "beta basket" model).
//!   Older runtimes lack it entirely; its first version lacks `claim_previews`.
//! - Runtimes before dTAO have a different `StakeInfo` layout → [`SnapshotError::PreDtao`].

use std::str::FromStr;
use std::sync::Arc;

use anyhow::{Context, Result};
use subxt::backend::LegacyBackend;
use subxt::dynamic;
pub use subxt::utils::AccountId32;
use subxt::{OnlineClient, SubstrateConfig};

type Acc = [u8; 32];

#[derive(Debug, scale_decode::DecodeAsType)]
struct AccountInfo {
    nonce: u32,
    data: AccountData,
}
#[derive(Debug, scale_decode::DecodeAsType)]
struct AccountData {
    free: u128,
}
#[derive(Debug, scale_decode::DecodeAsType)]
struct RawStakeInfo {
    hotkey: Acc,
    netuid: u16,
    stake: u64,
}
#[derive(Debug, scale_decode::DecodeAsType)]
struct RawPreview {
    hotkey: Acc,
    accrued_tao: u64,
    redeemable_tao: u64,
}

/// One stake position (coldkey → hotkey on a subnet).
#[derive(Debug, Clone)]
pub struct Position {
    pub hotkey: AccountId32,
    pub netuid: u16,
    /// Amount in RAO of the subnet's token (TAO on root, alpha elsewhere).
    pub amount_rao: u64,
    /// Pool price as (SubnetTAO, SubnetAlphaIn); `None` on root (price 1).
    pub pool: Option<(u64, u64)>,
}

impl Position {
    /// Value in RAO of TAO, using the pool price.
    pub fn value_rao(&self) -> u128 {
        match self.pool {
            None => self.amount_rao as u128,
            Some((_, 0)) => 0,
            Some((tao, alpha)) => self.amount_rao as u128 * tao as u128 / alpha as u128,
        }
    }
}

/// Root basket state for one validator.
#[derive(Debug, Clone)]
pub struct BasketPreview {
    pub hotkey: AccountId32,
    pub accrued_rao: u64,
    pub redeemable_rao: u64,
}

/// Everything TaoWatch reads for one coldkey at one block.
#[derive(Debug, Clone)]
pub struct WalletSnapshot {
    pub block: u32,
    pub timestamp_ms: u64,
    pub free_rao: u128,
    /// Transactions the coldkey has signed so far (`System.Account.nonce`).
    pub nonce: u32,
    pub positions: Vec<Position>,
    /// `None` before the basket runtime existed.
    pub claimable_rao: Option<u64>,
    /// Empty if the runtime's basket API has no previews yet.
    pub previews: Vec<BasketPreview>,
    /// `BasketClaimed(hotkey, coldkey)` per hotkey — basket *bookkeeping*, not TAO received
    /// (it also moves on stake changes). Only for locating claims; amounts come from events.
    /// Signed on chain: a stake move can leave it slightly negative (seen: -2).
    pub claimed_rao: Vec<(AccountId32, i64)>,
}

impl WalletSnapshot {
    pub fn stake_rao(&self) -> u128 {
        self.positions.iter().map(Position::value_rao).sum()
    }
    pub fn redeemable_rao(&self) -> Option<u64> {
        (!self.previews.is_empty()).then(|| self.previews.iter().map(|p| p.redeemable_rao).sum())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    /// The block's runtime predates dTAO; there is no comparable stake data.
    #[error("runtime at this block predates dTAO stake info")]
    PreDtao,
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

/// An on-chain event that concerns one tracked coldkey.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalletEvent {
    /// Index of the event within its block.
    pub index: u32,
    pub coldkey: AccountId32,
    pub kind: EventKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventKind {
    /// Basket redeemed for one validator; the TAO is staked onto root.
    Claim {
        hotkey: AccountId32,
        tao_rao: u64,
    },
    /// Coldkey-wide root claim total (emitted alongside per-validator `Claim`s). `None` on the
    /// pre-basket runtimes, whose `RootClaimed` names only the coldkey (automatic claims too):
    /// the amount is then the root stake the claim added (see [`Chain::root_stake_at`]).
    RootClaimTotal {
        tao_rao: Option<u64>,
    },
    StakeAdded {
        hotkey: AccountId32,
        netuid: u16,
        tao_rao: u64,
    },
    StakeRemoved {
        hotkey: AccountId32,
        netuid: u16,
        tao_rao: u64,
    },
    StakeMoved {
        from_hotkey: AccountId32,
        from_netuid: u16,
        to_hotkey: AccountId32,
        to_netuid: u16,
        tao_rao: u64,
    },
    StakeTransferredOut {
        to_coldkey: AccountId32,
        hotkey: AccountId32,
        netuid: u16,
        tao_rao: u64,
    },
    StakeTransferredIn {
        from_coldkey: AccountId32,
        hotkey: AccountId32,
        netuid: u16,
        tao_rao: u64,
    },
    TransferIn {
        from: AccountId32,
        tao_rao: u64,
    },
    TransferOut {
        to: AccountId32,
        tao_rao: u64,
    },
}

// Event field layouts, taken from the pinned metadata (backend/metadata/finney.scale).
#[derive(scale_decode::DecodeAsType)]
#[allow(dead_code)] // alpha and fee are decoded but not stored yet
struct EvStake(Acc, Acc, u64, u64, u16, u64); // coldkey, hotkey, tao, alpha, netuid, fee
/// `StakeAdded` / `StakeRemoved` in the first months of dTAO, before the fee field.
#[derive(scale_decode::DecodeAsType)]
#[allow(dead_code)]
struct EvStakeNoFee(Acc, Acc, u64, u64, u16); // coldkey, hotkey, tao, alpha, netuid

/// (coldkey, hotkey, tao, netuid) of a stake event, in the current or the early-dTAO layout.
fn decode_stake(ev: &subxt::events::Event<'_, SubstrateConfig>) -> Result<(Acc, Acc, u64, u16)> {
    match ev.decode_fields_unchecked_as::<EvStake>() {
        Ok(e) => Ok((e.0, e.1, e.2, e.4)),
        Err(first) => match ev.decode_fields_unchecked_as::<EvStakeNoFee>() {
            Ok(e) => Ok((e.0, e.1, e.2, e.4)),
            Err(_) => Err(first.into()),
        },
    }
}
#[derive(scale_decode::DecodeAsType)]
struct EvStakeMoved(Acc, Acc, u16, Acc, u16, u64); // coldkey, from_hotkey, from_netuid, to_hotkey, to_netuid, tao
#[derive(scale_decode::DecodeAsType)]
struct EvStakeTransferred(Acc, Acc, Acc, u16, u16, u64); // from_coldkey, to_coldkey, hotkey, from_netuid, to_netuid, tao
#[derive(scale_decode::DecodeAsType)]
struct EvStakeSwapped(Acc, Acc, u16, u16, u64); // coldkey, hotkey, from_netuid, to_netuid, tao
#[derive(scale_decode::DecodeAsType)]
struct EvRootClaimed {
    coldkey: Acc,
    tao: u64,
}
/// Pre-basket runtimes: `RootClaimed { coldkey }` without the amount.
#[derive(scale_decode::DecodeAsType)]
struct EvRootClaimedNoAmount {
    coldkey: Acc,
}
#[derive(scale_decode::DecodeAsType)]
struct EvBasketClaimed {
    hotkey: Acc,
    coldkey: Acc,
    tao: u64,
}
#[derive(scale_decode::DecodeAsType)]
struct EvTransfer {
    from: Acc,
    to: Acc,
    amount: u64,
}

pub fn parse_address(s: &str) -> Result<AccountId32> {
    AccountId32::from_str(s.trim()).map_err(|e| anyhow::anyhow!("invalid SS58 address: {e:?}"))
}

#[derive(Clone)]
pub struct Chain {
    api: OnlineClient<SubstrateConfig>,
    rpc: subxt_rpcs::RpcClient,
    /// Client at the head when connected: only its metadata is used, to build storage keys.
    keys: subxt::client::OnlineClientAtBlock<SubstrateConfig>,
}

impl Chain {
    pub async fn connect(url: &str) -> Result<Self> {
        // ws:// is allowed: a public read-only node (e.g. lite-finney on :9944) may not serve TLS.
        // The client speaks WebSocket only; an http(s) RPC URL (as providers list it) works over ws(s).
        let url = match url.split_once("://") {
            Some(("https", rest)) => format!("wss://{rest}"),
            Some(("http", rest)) => format!("ws://{rest}"),
            _ => url.to_owned(),
        };
        let rpc = subxt_rpcs::RpcClient::from_insecure_url(&url).await.context("connect")?;
        let backend = LegacyBackend::<SubstrateConfig>::builder().build(rpc.clone());
        let api = OnlineClient::<SubstrateConfig>::from_backend(Arc::new(backend)).await?;
        let keys = api.at_current_block().await?;
        Ok(Self { api, rpc, keys })
    }

    pub fn client(&self) -> &OnlineClient<SubstrateConfig> {
        &self.api
    }

    pub async fn head(&self) -> Result<u32> {
        Ok(self.api.at_current_block().await?.block_number() as u32)
    }

    /// Snapshot at the current best block.
    pub async fn snapshot(&self, coldkey: &AccountId32) -> Result<WalletSnapshot, SnapshotError> {
        let at = self.api.at_current_block().await.map_err(anyhow::Error::from)?;
        let block = at.block_number() as u32;
        snapshot_inner(&at, block, coldkey, true).await
    }

    /// Snapshot at a historical block (needs an archive node for old blocks). `basket: false`
    /// skips the basket calls, for blocks known to be older than the basket runtime.
    pub async fn snapshot_at(&self, block: u32, coldkey: &AccountId32, basket: bool) -> Result<WalletSnapshot, SnapshotError> {
        let at = self.api.at_block(block).await.map_err(anyhow::Error::from)?;
        snapshot_inner(&at, block, coldkey, basket).await
    }

    /// Cumulative claimed RAO for (hotkey, coldkey) at a block; 0 if absent.
    pub async fn basket_claimed_at(&self, block: u32, hotkey: &AccountId32, coldkey: &AccountId32) -> Result<i64> {
        let key = self
            .keys
            .storage()
            .entry(dynamic::storage::<(Acc, Acc), i64>("SubtensorModule", "BasketClaimed"))?
            .fetch_key((hotkey.0, coldkey.0))?;
        Ok(match self.raw_storage(block, key).await? {
            Some(v) => i64::from_le_bytes(v.get(..8).context("BasketClaimed: short value")?.try_into()?),
            None => 0,
        })
    }

    /// One storage value at an old block by its raw key: just the block hash and the value.
    ///
    /// Going through `at_block` would also fetch the block's runtime version (and metadata on
    /// each runtime upgrade), which archives meter as "historical work" and throttle hard. The
    /// values read this way (account, basket bookkeeping, a dTAO marker) have a fixed layout and
    /// keys that never changed, so the head's metadata builds the key and the bytes decode by hand.
    async fn raw_storage(&self, block: u32, key: Vec<u8>) -> Result<Option<Vec<u8>>> {
        let hash: Option<String> = self.rpc.request("chain_getBlockHash", subxt_rpcs::rpc_params![block]).await?;
        let hash = hash.with_context(|| format!("no block {block}"))?;
        let value: Option<String> =
            self.rpc.request("state_getStorage", subxt_rpcs::rpc_params![format!("0x{}", hex::encode(key)), hash]).await?;
        value.map(|v| hex::decode(v.trim_start_matches("0x")).context("storage value hex")).transpose()
    }

    /// Block timestamp (ms) and the events of `block` that touch any of `tracked`.
    pub async fn wallet_events(&self, block: u32, tracked: &std::collections::HashSet<Acc>) -> Result<(u64, Vec<WalletEvent>)> {
        let at = self.api.at_block(block).await?;
        let ts: u64 = at.storage().fetch(dynamic::storage::<(), u64>("Timestamp", "Now"), ()).await?.decode()?;
        if tracked.is_empty() {
            return Ok((ts, vec![]));
        }
        let events = at.events().fetch().await?;
        let mut out = Vec::new();
        for ev in events.iter() {
            let ev = ev?;
            let index = ev.index();
            let mut push = |coldkey: Acc, kind: EventKind| {
                if tracked.contains(&coldkey) {
                    out.push(WalletEvent { index, coldkey: AccountId32(coldkey), kind });
                }
            };
            match (ev.pallet_name(), ev.event_name()) {
                ("SubtensorModule", "BasketClaimed") => {
                    let e: EvBasketClaimed = ev.decode_fields_unchecked_as()?;
                    push(e.coldkey, EventKind::Claim { hotkey: AccountId32(e.hotkey), tao_rao: e.tao });
                }
                ("SubtensorModule", "RootClaimed") => match ev.decode_fields_unchecked_as::<EvRootClaimed>() {
                    Ok(e) => push(e.coldkey, EventKind::RootClaimTotal { tao_rao: Some(e.tao) }),
                    Err(first) => match ev.decode_fields_unchecked_as::<EvRootClaimedNoAmount>() {
                        Ok(e) => push(e.coldkey, EventKind::RootClaimTotal { tao_rao: None }),
                        Err(_) => return Err(first.into()),
                    },
                },
                ("SubtensorModule", "StakeAdded") => {
                    let (ck, hk, tao, netuid) = decode_stake(&ev)?;
                    push(ck, EventKind::StakeAdded { hotkey: AccountId32(hk), netuid, tao_rao: tao });
                }
                ("SubtensorModule", "StakeRemoved") => {
                    let (ck, hk, tao, netuid) = decode_stake(&ev)?;
                    push(ck, EventKind::StakeRemoved { hotkey: AccountId32(hk), netuid, tao_rao: tao });
                }
                ("SubtensorModule", "StakeMoved") => {
                    let e: EvStakeMoved = ev.decode_fields_unchecked_as()?;
                    push(
                        e.0,
                        EventKind::StakeMoved {
                            from_hotkey: AccountId32(e.1),
                            from_netuid: e.2,
                            to_hotkey: AccountId32(e.3),
                            to_netuid: e.4,
                            tao_rao: e.5,
                        },
                    );
                }
                ("SubtensorModule", "StakeSwapped") => {
                    let e: EvStakeSwapped = ev.decode_fields_unchecked_as()?;
                    push(
                        e.0,
                        EventKind::StakeMoved {
                            from_hotkey: AccountId32(e.1),
                            from_netuid: e.2,
                            to_hotkey: AccountId32(e.1),
                            to_netuid: e.3,
                            tao_rao: e.4,
                        },
                    );
                }
                ("SubtensorModule", "StakeTransferred") => {
                    let e: EvStakeTransferred = ev.decode_fields_unchecked_as()?;
                    push(
                        e.0,
                        EventKind::StakeTransferredOut {
                            to_coldkey: AccountId32(e.1),
                            hotkey: AccountId32(e.2),
                            netuid: e.3,
                            tao_rao: e.5,
                        },
                    );
                    push(
                        e.1,
                        EventKind::StakeTransferredIn {
                            from_coldkey: AccountId32(e.0),
                            hotkey: AccountId32(e.2),
                            netuid: e.4,
                            tao_rao: e.5,
                        },
                    );
                }
                ("Balances", "Transfer") => {
                    let e: EvTransfer = ev.decode_fields_unchecked_as()?;
                    push(e.from, EventKind::TransferOut { to: AccountId32(e.to), tao_rao: e.amount });
                    push(e.to, EventKind::TransferIn { from: AccountId32(e.from), tao_rao: e.amount });
                }
                _ => {}
            }
        }
        collapse(&mut out);
        Ok((ts, out))
    }

    /// Whether `block` runs dTAO: subnet 1 has an alpha pool. One cheap storage read, so it can
    /// bisect the launch and settle blocks whose stake API fails instead of reading as pre-dTAO.
    pub async fn is_dtao_at(&self, block: u32) -> Result<bool> {
        let key = self.keys.storage().entry(dynamic::storage::<(u16,), u64>("SubtensorModule", "SubnetAlphaIn"))?.fetch_key((1u16,))?;
        Ok(self.raw_storage(block, key).await?.is_some())
    }

    /// `(nonce, free)` of `coldkey` at `block` ((0, 0) for an account that does not exist yet).
    pub async fn account_at(&self, block: u32, coldkey: &AccountId32) -> Result<AccountState> {
        let key = self.keys.storage().entry(dynamic::storage::<(Acc,), AccountInfo>("System", "Account"))?.fetch_key((coldkey.0,))?;
        match self.raw_storage(block, key).await? {
            Some(v) => decode_account(&v),
            None => Ok(AccountState::default()),
        }
    }

    /// Every block in `(from, to]` where the coldkey's account changed, oldest first: its nonce
    /// (it signed a stake, unstake, move, transfer or claim) or its free balance (e.g. a
    /// transfer in). One cheap storage read per probe. `s_from` / `s_to` are the known states.
    pub async fn account_change_blocks(
        &self,
        coldkey: &AccountId32,
        from: u32,
        s_from: AccountState,
        to: u32,
        s_to: AccountState,
    ) -> Result<Vec<u32>> {
        bisect_changes(from, s_from, to, s_to, |b| self.account_at(b, coldkey)).await
    }

    /// Wallet state before dTAO, from raw storage only (no runtime API existed for it): free
    /// balance, nonce and TAO staked per hotkey (`Stake(hotkey, coldkey)`, all as root, netuid 0).
    /// Hotkeys come from `StakingHotkeys` where the runtime has it, plus `known` (hotkeys seen
    /// in other snapshots). Also returns `TotalColdkeyStake`, to tell whether a hotkey is missing.
    pub async fn pre_dtao_snapshot_at(&self, block: u32, coldkey: &AccountId32, known: &[AccountId32]) -> Result<(WalletSnapshot, u64)> {
        let account = self.account_at(block, coldkey).await?;
        let timestamp_ms = self.timestamp_at(block).await?;
        let mut hotkeys = self.staking_hotkeys_at(block, coldkey).await?;
        for h in known {
            if !hotkeys.iter().any(|x| x.0 == h.0) {
                hotkeys.push(*h);
            }
        }
        let mut positions = Vec::new();
        for hotkey in hotkeys {
            let amount_rao = self.pre_dtao_stake_at(block, &hotkey, coldkey).await?;
            if amount_rao > 0 {
                positions.push(Position { hotkey, netuid: ROOT, amount_rao, pool: None });
            }
        }
        let total = self.total_coldkey_stake_at(block, coldkey).await?;
        let snap = WalletSnapshot {
            block,
            timestamp_ms,
            free_rao: account.free_rao,
            nonce: account.nonce,
            positions,
            claimable_rao: None,
            previews: Vec::new(),
            claimed_rao: Vec::new(),
        };
        Ok((snap, total))
    }

    /// Pre-dTAO `Stake(hotkey, coldkey)`: TAO staked (Blake2_128Concat hotkey, Identity coldkey).
    pub async fn pre_dtao_stake_at(&self, block: u32, hotkey: &AccountId32, coldkey: &AccountId32) -> Result<u64> {
        let key = storage_key("Stake", &[blake2_128_concat(&hotkey.0), coldkey.0.to_vec()].concat());
        Ok(match self.raw_storage(block, key).await? {
            Some(v) => u64::from_le_bytes(v.get(..8).context("Stake: short value")?.try_into()?),
            None => 0,
        })
    }

    /// Pre-dTAO `TotalColdkeyStake(coldkey)` (Identity key).
    pub async fn total_coldkey_stake_at(&self, block: u32, coldkey: &AccountId32) -> Result<u64> {
        Ok(match self.raw_storage(block, storage_key("TotalColdkeyStake", &coldkey.0)).await? {
            Some(v) => u64::from_le_bytes(v.get(..8).context("TotalColdkeyStake: short value")?.try_into()?),
            None => 0,
        })
    }

    /// `StakingHotkeys(coldkey)` (Blake2_128Concat key, `Vec<AccountId>`); empty where absent.
    pub async fn staking_hotkeys_at(&self, block: u32, coldkey: &AccountId32) -> Result<Vec<AccountId32>> {
        match self.raw_storage(block, storage_key("StakingHotkeys", &blake2_128_concat(&coldkey.0))).await? {
            Some(v) => decode_accounts(&v),
            None => Ok(Vec::new()),
        }
    }

    /// Block time (ms) by a raw read of `Timestamp.Now`.
    pub async fn timestamp_at(&self, block: u32) -> Result<u64> {
        let key = [sp_crypto_hashing::twox_128(b"Timestamp"), sp_crypto_hashing::twox_128(b"Now")].concat();
        let v = self.raw_storage(block, key).await?.with_context(|| format!("no timestamp at {block}"))?;
        Ok(u64::from_le_bytes(v.get(..8).context("Timestamp.Now: short value")?.try_into()?))
    }

    /// The coldkey's root share entry for `hotkey` at `block`, as stored (for change detection).
    pub async fn root_shares_at(&self, block: u32, hotkey: &AccountId32, coldkey: &AccountId32) -> Result<PoolValue> {
        let tail = [blake2_128_concat(&hotkey.0), blake2_128_concat(&coldkey.0), ROOT.to_le_bytes().to_vec()].concat();
        if let Some(v) = self.raw_storage(block, storage_key("Alpha", &tail)).await? {
            return PoolValue::fixed(&v);
        }
        match self.raw_storage(block, storage_key("AlphaV2", &tail)).await? {
            Some(v) => PoolValue::safe_float(&v),
            None => Ok(PoolValue::ZERO),
        }
    }

    /// Root stake (TAO, in rao) of `coldkey` on `hotkey` at `block`: its pool shares times the
    /// hotkey's root alpha over the pool's total shares. Raw reads, valid on every dTAO runtime
    /// (`Alpha` / `TotalHotkeyShares` as U64F64, later `…V2` as SafeFloat).
    pub async fn root_stake_at(&self, block: u32, hotkey: &AccountId32, coldkey: &AccountId32) -> Result<u64> {
        let shares = self.root_shares_at(block, hotkey, coldkey).await?;
        if shares == PoolValue::ZERO {
            return Ok(0);
        }
        let hot = [blake2_128_concat(&hotkey.0), ROOT.to_le_bytes().to_vec()].concat();
        let total = match self.raw_storage(block, storage_key("TotalHotkeyShares", &hot)).await? {
            Some(v) => PoolValue::fixed(&v)?,
            None => match self.raw_storage(block, storage_key("TotalHotkeySharesV2", &hot)).await? {
                Some(v) => PoolValue::safe_float(&v)?,
                None => PoolValue::ZERO,
            },
        };
        let alpha = match self.raw_storage(block, storage_key("TotalHotkeyAlpha", &hot)).await? {
            Some(v) => u64::from_le_bytes(v.get(..8).context("TotalHotkeyAlpha: short value")?.try_into()?),
            None => 0,
        };
        let total = total.to_f64();
        anyhow::ensure!(total > 0.0, "root pool of {hotkey} has no shares at {block}");
        Ok((shares.to_f64() / total * alpha as f64).round() as u64)
    }

    /// Every block in `(from, to]` where the coldkey's root shares on `hotkey` changed, oldest
    /// first: its own stakes and moves, and claims (whose TAO is staked onto root).
    pub async fn root_share_change_blocks(
        &self,
        hotkey: &AccountId32,
        coldkey: &AccountId32,
        from: u32,
        v_from: PoolValue,
        to: u32,
        v_to: PoolValue,
    ) -> Result<Vec<u32>> {
        bisect_changes(from, v_from, to, v_to, |b| self.root_shares_at(b, hotkey, coldkey)).await
    }

    /// Every block in `(from, to]` where the `BasketClaimed(hotkey, coldkey)` bookkeeping
    /// changed, oldest first. It moves on claims (manual or automatic) and on stake changes, and
    /// its jump is NOT the TAO received: confirm claims and amounts with [`Chain::wallet_events`].
    pub async fn basket_change_blocks(
        &self,
        hotkey: &AccountId32,
        coldkey: &AccountId32,
        from: u32,
        v_from: i64,
        to: u32,
        v_to: i64,
    ) -> Result<Vec<u32>> {
        bisect_changes(from, v_from, to, v_to, |b| self.basket_claimed_at(b, hotkey, coldkey)).await
    }
}

/// `AccountInfo { nonce: u32, consumers: u32, providers: u32, sufficients: u32, data: { free: u128, .. } }`.
fn decode_account(v: &[u8]) -> Result<AccountState> {
    anyhow::ensure!(v.len() >= 32, "System.Account: short value ({} bytes)", v.len());
    Ok(AccountState { nonce: u32::from_le_bytes(v[0..4].try_into()?), free_rao: u128::from_le_bytes(v[16..32].try_into()?) })
}

const ROOT: u16 = 0;

/// SCALE `Vec<AccountId32>`: a compact length, then 32 bytes each.
fn decode_accounts(v: &[u8]) -> Result<Vec<AccountId32>> {
    let first = *v.first().context("empty Vec")?;
    let (n, skip) = match first & 3 {
        0 => ((first >> 2) as usize, 1),
        1 => ((u16::from_le_bytes(v.get(..2).context("short compact")?.try_into()?) >> 2) as usize, 2),
        2 => ((u32::from_le_bytes(v.get(..4).context("short compact")?.try_into()?) >> 2) as usize, 4),
        _ => anyhow::bail!("compact length too large"),
    };
    let body = v.get(skip..skip + 32 * n).context("Vec<AccountId32>: short value")?;
    Ok(body.as_chunks::<32>().0.iter().map(|c| AccountId32(*c)).collect())
}

/// `twox128(SubtensorModule) ++ twox128(item) ++ tail`. Built by hand because some items
/// read here (`Alpha`, `TotalHotkeyShares`) only exist in older runtimes' metadata.
fn storage_key(item: &str, tail: &[u8]) -> Vec<u8> {
    [&sp_crypto_hashing::twox_128(b"SubtensorModule")[..], &sp_crypto_hashing::twox_128(item.as_bytes())[..], tail].concat()
}

fn blake2_128_concat(b: &[u8]) -> Vec<u8> {
    [&sp_crypto_hashing::blake2_128(b)[..], b].concat()
}

/// A share-pool number as stored: U64F64 (`exp == FIXED`) or SafeFloat (`mantissa * 10^exp`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolValue {
    mantissa: u128,
    exp: i64,
}

impl PoolValue {
    const FIXED: i64 = i64::MIN;
    pub const ZERO: PoolValue = PoolValue { mantissa: 0, exp: 0 };

    fn fixed(v: &[u8]) -> Result<Self> {
        let bits = u128::from_le_bytes(v.get(..16).context("U64F64: short value")?.try_into()?);
        Ok(if bits == 0 { Self::ZERO } else { Self { mantissa: bits, exp: Self::FIXED } })
    }

    fn safe_float(v: &[u8]) -> Result<Self> {
        anyhow::ensure!(v.len() >= 24, "SafeFloat: short value ({} bytes)", v.len());
        let mantissa = u128::from_le_bytes(v[..16].try_into()?);
        Ok(if mantissa == 0 { Self::ZERO } else { Self { mantissa, exp: i64::from_le_bytes(v[16..24].try_into()?) } })
    }

    fn to_f64(self) -> f64 {
        match self.exp {
            Self::FIXED => self.mantissa as f64 / 18_446_744_073_709_551_616.0,
            e => self.mantissa as f64 * 10f64.powi(e.clamp(-300, 300) as i32),
        }
    }
}

/// `System.Account` fields that change when the coldkey acts or receives TAO.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AccountState {
    pub nonce: u32,
    pub free_rao: u128,
}

/// Blocks in `(from, to]` where `read` changes value, oldest first, by bisection. A stretch
/// whose ends are equal is taken as unchanged (a change and its exact reversal inside it is
/// missed; with the nonce in the state that cannot happen for the account's own actions).
async fn bisect_changes<T, F, Fut>(from: u32, v_from: T, to: u32, v_to: T, read: F) -> Result<Vec<u32>>
where
    T: PartialEq + Copy,
    F: Fn(u32) -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let mut out = Vec::new();
    let mut stack = vec![(from, v_from, to, v_to)];
    while let Some((lo, v_lo, hi, v_hi)) = stack.pop() {
        if v_lo == v_hi || hi <= lo {
            continue;
        }
        if hi - lo == 1 {
            out.push(hi);
            continue;
        }
        let mid = lo + (hi - lo) / 2;
        let v_mid = read(mid).await?;
        stack.push((lo, v_lo, mid, v_mid));
        stack.push((mid, v_mid, hi, v_hi));
    }
    out.sort_unstable();
    Ok(out)
}

/// Pallet account that holds staked TAO (`modlsubtensr…`): transfers to/from it are the money
/// leg of a stake / unstake, not a payment.
const STAKE_POOL_PREFIX: &[u8] = b"modlsubtensr";

/// One user action, one event. The chain reports a move (or swap / stake transfer) as
/// `StakeRemoved` + `StakeAdded` + `StakeMoved`, and a stake as `Transfer` (to the pool account)
/// + `StakeAdded`. Keep the event that describes the action and drop its parts.
fn collapse(events: &mut Vec<WalletEvent>) {
    let mut drop = vec![false; events.len()];
    for (i, e) in events.iter().enumerate() {
        match &e.kind {
            EventKind::TransferIn { from: other, .. } | EventKind::TransferOut { to: other, .. }
                if other.0.starts_with(STAKE_POOL_PREFIX) =>
            {
                drop[i] = true;
            }
            _ => {}
        }
    }
    for i in 0..events.len() {
        // (coldkey, hotkey, netuid) of the removed and of the added part.
        let (removed, added) = match &events[i].kind {
            EventKind::StakeMoved { from_hotkey, from_netuid, to_hotkey, to_netuid, .. } => {
                (Some((&events[i].coldkey, from_hotkey, *from_netuid)), Some((&events[i].coldkey, to_hotkey, *to_netuid)))
            }
            EventKind::StakeTransferredOut { hotkey, netuid, .. } => (Some((&events[i].coldkey, hotkey, *netuid)), None),
            EventKind::StakeTransferredIn { hotkey, netuid, .. } => (None, Some((&events[i].coldkey, hotkey, *netuid))),
            _ => continue,
        };
        // The parts come just before the summary event: take the nearest unclaimed match.
        let mut part = |want: (&AccountId32, &AccountId32, u16), added: bool| {
            if let Some(j) = (0..i).rev().find(|&j| {
                !drop[j]
                    && events[j].coldkey == *want.0
                    && match &events[j].kind {
                        EventKind::StakeAdded { hotkey, netuid, .. } if added => hotkey == want.1 && *netuid == want.2,
                        EventKind::StakeRemoved { hotkey, netuid, .. } if !added => hotkey == want.1 && *netuid == want.2,
                        _ => false,
                    }
            }) {
                drop[j] = true;
            }
        };
        if let Some(r) = removed {
            part(r, false);
        }
        if let Some(a) = added {
            part(a, true);
        }
    }
    let mut keep = drop.iter().map(|d| !d);
    events.retain(|_| keep.next().unwrap_or(true));
}

/// True when a runtime API (or one of its methods) does not exist at this block's runtime.
fn api_missing(msg: &str) -> bool {
    msg.contains("not found in trait")
        || (msg.contains("Runtime API trait") && msg.contains("not found"))
        || msg.contains("Cannot get Runtime API info")
}

/// Wrap any subxt error with a short description of what we were reading.
fn ctx<E>(what: &'static str) -> impl FnOnce(E) -> anyhow::Error
where
    E: std::error::Error + Send + Sync + 'static,
{
    move |e| anyhow::Error::from(e).context(what)
}

#[derive(Debug, scale_decode::DecodeAsType)]
struct RawIdentity {
    name: Vec<u8>,
}

impl Chain {
    /// The top validators: every hotkey registered on the root subnet (netuid 0), which only
    /// admits the largest stakes (64 slots on finney).
    pub async fn top_validators(&self) -> Result<Vec<AccountId32>> {
        let at = self.api.at_current_block().await?;
        let mut out = Vec::new();
        let mut it = at.storage().iter(dynamic::storage::<(u16, u16), Acc>("SubtensorModule", "Keys"), (0u16,)).await?;
        while let Some(kv) = it.next().await {
            out.push(AccountId32(kv?.value().decode()?));
        }
        Ok(out)
    }

    /// On-chain name of a validator hotkey: `IdentitiesV2(Owner(hotkey)).name`, trimmed.
    /// `None` when the owner has set no identity (or an empty name).
    pub async fn validator_name(&self, hotkey: &AccountId32) -> Result<Option<String>> {
        let at = self.api.at_current_block().await?;
        let owner: Acc = match at.storage().try_fetch(dynamic::storage::<(Acc,), Acc>("SubtensorModule", "Owner"), (hotkey.0,)).await? {
            Some(v) => v.decode()?,
            None => return Ok(None),
        };
        let id = at.storage().try_fetch(dynamic::storage::<(Acc,), RawIdentity>("SubtensorModule", "IdentitiesV2"), (owner,)).await?;
        Ok(match id {
            Some(v) => Some(String::from_utf8_lossy(&v.decode()?.name).trim().to_owned()).filter(|n| !n.is_empty()),
            None => None,
        })
    }
}

/// Live and historical snapshots share this one code path.
async fn snapshot_inner(
    at: &subxt::client::OnlineClientAtBlock<SubstrateConfig>,
    block: u32,
    coldkey: &AccountId32,
    basket: bool,
) -> Result<WalletSnapshot, SnapshotError> {
    let ck = coldkey.0;

    let timestamp_ms: u64 = at
        .storage()
        .fetch(dynamic::storage::<(), u64>("Timestamp", "Now"), ())
        .await
        .map_err(ctx("Timestamp.Now"))?
        .decode()
        .map_err(ctx("decode Timestamp.Now"))?;

    // A never-funded account has no System.Account entry: that is 0, other errors propagate.
    let account = match at
        .storage()
        .try_fetch(dynamic::storage::<(Acc,), AccountInfo>("System", "Account"), (ck,))
        .await
        .map_err(ctx("System.Account"))?
    {
        Some(v) => v.decode().map_err(ctx("decode System.Account"))?,
        None => AccountInfo { nonce: 0, data: AccountData { free: 0 } },
    };
    let (free_rao, nonce) = (account.data.free, account.nonce);

    let raw: Vec<RawStakeInfo> = match at
        .runtime_apis()
        .call(dynamic::runtime_api_call::<_, Vec<RawStakeInfo>>("StakeInfoRuntimeApi", "get_stake_info_for_coldkey", (ck,)))
        .await
    {
        Ok(v) => v,
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("decode") || msg.contains("not found") {
                return Err(SnapshotError::PreDtao);
            }
            return Err(anyhow::Error::from(e).context("get_stake_info_for_coldkey").into());
        }
    };

    let mut positions = Vec::new();
    for s in raw.into_iter().filter(|s| s.stake > 0) {
        let pool = if s.netuid == 0 {
            None
        } else {
            let tao: u64 = at
                .storage()
                .fetch(dynamic::storage::<(u16,), u64>("SubtensorModule", "SubnetTAO"), (s.netuid,))
                .await
                .map_err(ctx("SubnetTAO"))?
                .decode()
                .map_err(ctx("decode SubnetTAO"))?;
            let alpha: u64 = at
                .storage()
                .fetch(dynamic::storage::<(u16,), u64>("SubtensorModule", "SubnetAlphaIn"), (s.netuid,))
                .await
                .map_err(ctx("SubnetAlphaIn"))?
                .decode()
                .map_err(ctx("decode SubnetAlphaIn"))?;
            Some((tao, alpha))
        };
        positions.push(Position { hotkey: AccountId32(s.hotkey), netuid: s.netuid, amount_rao: s.stake, pool });
    }

    // Basket API is absent on older runtimes: that is `None`. Any other error (rate limit,
    // timeout) must propagate so the caller retries instead of storing a false "no data".
    let claimable_rao: Option<u64> = if !basket {
        None
    } else {
        match at.runtime_apis().call(dynamic::runtime_api_call::<_, u64>("BetaBasketRuntimeApi", "get_root_basket_owed", (ck,))).await {
            Ok(v) => Some(v),
            Err(e) if api_missing(&e.to_string()) => None,
            Err(e) => return Err(anyhow::Error::from(e).context("get_root_basket_owed").into()),
        }
    };

    let mut previews = Vec::new();
    let mut claimed_rao = Vec::new();
    if claimable_rao.is_some() {
        // The first basket runtime has no `get_root_basket_claim_previews`.
        match at
            .runtime_apis()
            .call(dynamic::runtime_api_call::<_, Vec<RawPreview>>("BetaBasketRuntimeApi", "get_root_basket_claim_previews", (ck,)))
            .await
        {
            Ok(v) => {
                previews = v
                    .into_iter()
                    .map(|p| BasketPreview { hotkey: AccountId32(p.hotkey), accrued_rao: p.accrued_tao, redeemable_rao: p.redeemable_tao })
                    .collect();
            }
            Err(e) if api_missing(&e.to_string()) => {}
            Err(e) => return Err(anyhow::Error::from(e).context("get_root_basket_claim_previews").into()),
        }
        let mut hotkeys: Vec<Acc> = positions.iter().filter(|p| p.netuid == 0).map(|p| p.hotkey.0).collect();
        hotkeys.extend(previews.iter().map(|p| p.hotkey.0));
        hotkeys.sort();
        hotkeys.dedup();
        for hk in hotkeys {
            let addr = dynamic::storage::<(Acc, Acc), i64>("SubtensorModule", "BasketClaimed");
            let v = match at.storage().try_fetch(addr, (hk, ck)).await.map_err(ctx("BasketClaimed"))? {
                Some(v) => v.decode().map_err(ctx("decode BasketClaimed"))?,
                None => 0,
            };
            claimed_rao.push((AccountId32(hk), v));
        }
    }

    Ok(WalletSnapshot { block, timestamp_ms, free_rao, nonce, positions, claimable_rao, previews, claimed_rao })
}

#[cfg(test)]
mod bisect_tests {
    use super::*;

    #[test]
    fn decodes_raw_account_info() {
        let mut v = vec![0u8; 80];
        v[0..4].copy_from_slice(&38u32.to_le_bytes());
        v[16..32].copy_from_slice(&664_500_314u128.to_le_bytes());
        assert_eq!(decode_account(&v).unwrap(), AccountState { nonce: 38, free_rao: 664_500_314 });
        assert!(decode_account(&v[..20]).is_err());
    }

    #[test]
    fn decodes_account_vectors() {
        let mut v = vec![2 << 2];
        v.extend([1u8; 32]);
        v.extend([2u8; 32]);
        let got = decode_accounts(&v).unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[1].0, [2u8; 32]);
        assert!(decode_accounts(&v[..40]).is_err());
        assert_eq!(decode_accounts(&[0]).unwrap().len(), 0);
    }

    #[test]
    fn storage_keys_and_pool_values() {
        // twox128("Sudo") is a well-known prefix.
        assert_eq!(hex::encode(sp_crypto_hashing::twox_128(b"Sudo")), "5c0d1176a568c1f92944340dbfed9e9c");
        assert_eq!(storage_key("Alpha", &[1, 2]).len(), 34);
        // U64F64 1.5 and SafeFloat 15 * 10^-1.
        let fixed = PoolValue::fixed(&(3u128 << 63).to_le_bytes()).unwrap();
        assert_eq!(fixed.to_f64(), 1.5);
        let sf = PoolValue::safe_float(&[15u128.to_le_bytes().to_vec(), (-1i64).to_le_bytes().to_vec()].concat()).unwrap();
        assert!((sf.to_f64() - 1.5).abs() < 1e-12);
        assert_eq!(PoolValue::fixed(&[0u8; 16]).unwrap(), PoolValue::ZERO);
    }

    /// A value that steps up at the given blocks; counts reads.
    async fn run(steps: &[u32], from: u32, to: u32) -> (Vec<u32>, usize) {
        let reads = std::cell::Cell::new(0);
        let at = |b: u32| steps.iter().filter(|s| **s <= b).count();
        let found = bisect_changes(from, at(from), to, at(to), |b| {
            reads.set(reads.get() + 1);
            std::future::ready(Ok(at(b)))
        })
        .await
        .unwrap();
        (found, reads.get())
    }

    #[tokio::test]
    async fn finds_every_change_oldest_first() {
        let (found, reads) = run(&[1_000_050, 1_000_051, 1_049_999], 1_000_000, 1_050_400).await;
        assert_eq!(found, [1_000_050, 1_000_051, 1_049_999]);
        assert!(reads < 60, "{reads} reads"); // ~16 per change over a weekly stretch
    }

    #[tokio::test]
    async fn unchanged_stretch_costs_nothing() {
        assert_eq!(run(&[5], 10, 50_000).await, (vec![], 0));
        assert_eq!(run(&[11], 10, 11).await, (vec![11], 0));
    }
}

#[cfg(test)]
mod collapse_tests {
    use super::*;

    fn ev(index: u32, ck: u8, kind: EventKind) -> WalletEvent {
        WalletEvent { index, coldkey: AccountId32([ck; 32]), kind }
    }
    fn hk(b: u8) -> AccountId32 {
        AccountId32([b; 32])
    }
    fn pool() -> AccountId32 {
        let mut a = [0u8; 32];
        a[..12].copy_from_slice(STAKE_POOL_PREFIX);
        AccountId32(a)
    }

    #[test]
    fn a_move_is_one_event() {
        // Block #9605664 on finney: removed + added + moved for one move of 381.42 τ.
        let mut v = vec![
            ev(185, 1, EventKind::StakeRemoved { hotkey: hk(7), netuid: 0, tao_rao: 5 }),
            ev(186, 1, EventKind::StakeAdded { hotkey: hk(8), netuid: 0, tao_rao: 5 }),
            ev(187, 1, EventKind::StakeMoved { from_hotkey: hk(7), from_netuid: 0, to_hotkey: hk(8), to_netuid: 0, tao_rao: 5 }),
        ];
        collapse(&mut v);
        assert_eq!(v.len(), 1);
        assert!(matches!(v[0].kind, EventKind::StakeMoved { .. }));
    }

    #[test]
    fn a_stake_drops_its_pool_transfer_but_not_real_transfers() {
        // Block #9533194: Transfer to modlsubtensr… + StakeAdded for one stake of 10 τ.
        let mut v = vec![
            ev(260, 1, EventKind::TransferOut { to: pool(), tao_rao: 10 }),
            ev(262, 1, EventKind::StakeAdded { hotkey: hk(7), netuid: 0, tao_rao: 10 }),
            ev(270, 1, EventKind::TransferOut { to: hk(9), tao_rao: 3 }),
        ];
        collapse(&mut v);
        assert_eq!(v.iter().map(|e| e.index).collect::<Vec<_>>(), [262, 270]);
    }

    #[test]
    fn unrelated_stakes_in_the_same_block_stay() {
        let mut v = vec![
            ev(1, 1, EventKind::StakeAdded { hotkey: hk(9), netuid: 3, tao_rao: 1 }),
            ev(2, 1, EventKind::StakeRemoved { hotkey: hk(7), netuid: 0, tao_rao: 5 }),
            ev(3, 1, EventKind::StakeAdded { hotkey: hk(8), netuid: 0, tao_rao: 5 }),
            ev(4, 1, EventKind::StakeMoved { from_hotkey: hk(7), from_netuid: 0, to_hotkey: hk(8), to_netuid: 0, tao_rao: 5 }),
        ];
        collapse(&mut v);
        assert_eq!(v.iter().map(|e| e.index).collect::<Vec<_>>(), [1, 4]);
    }
}
