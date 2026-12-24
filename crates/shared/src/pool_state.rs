use crate::types::DexKind;
use alloy::eips::BlockId;
use alloy::primitives::{Address, B256, I256, U256};
use alloy::providers::Provider;
use alloy::rpc::types::Log;
use alloy::sol;
use alloy::sol_types::SolEvent;
use alloy::transports::Transport;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};

pub const DEFAULT_MAX_REORG_HISTORY: usize = 64;

sol! {
    // Canonical Uniswap V2 Pair events & view
    #[sol(rpc)]
    interface IUniswapV2PairState {
        event Sync(uint112 reserve0, uint112 reserve1);
        function token0() external view returns (address);
        function token1() external view returns (address);
        function getReserves() external view returns (uint112 reserve0, uint112 reserve1, uint32 blockTimestampLast);
    }

    // Canonical Aerodrome V2 Pool events & view (uint256 reserves in Sync)
    #[sol(rpc)]
    interface IAerodromeV2PoolState {
        event Sync(uint256 reserve0, uint256 reserve1);
        function token0() external view returns (address);
        function token1() external view returns (address);
        function stable() external view returns (bool);
        function getReserves() external view returns (uint256 reserve0, uint256 reserve1, uint256 blockTimestampLast);
    }

    // Canonical Uniswap V3 Pool events & views
    #[sol(rpc)]
    interface IUniswapV3PoolState {
        event Swap(
            address indexed sender,
            address indexed recipient,
            int256 amount0,
            int256 amount1,
            uint160 sqrtPriceX96,
            uint128 liquidity,
            int24 tick
        );
        event Mint(
            address sender,
            address indexed owner,
            int24 indexed tickLower,
            int24 indexed tickUpper,
            uint128 amount,
            uint256 amount0,
            uint256 amount1
        );
        event Burn(
            address indexed owner,
            int24 indexed tickLower,
            int24 indexed tickUpper,
            uint128 amount,
            uint256 amount0,
            uint256 amount1
        );
        function token0() external view returns (address);
        function token1() external view returns (address);
        function fee() external view returns (uint24);
        function liquidity() external view returns (uint128);
        function slot0() external view returns (
            uint160 sqrtPriceX96,
            int24 tick,
            uint16 observationIndex,
            uint16 observationCardinality,
            uint16 observationCardinalityNext,
            uint8 feeProtocol,
            bool unlocked
        );
    }

    // Canonical Aerodrome Slipstream CLPool views (6-tuple slot0 without feeProtocol)
    #[sol(rpc)]
    interface IAerodromeCLPoolState {
        function token0() external view returns (address);
        function token1() external view returns (address);
        function tickSpacing() external view returns (int24);
        function liquidity() external view returns (uint128);
        function slot0() external view returns (
            uint160 sqrtPriceX96,
            int24 tick,
            uint16 observationIndex,
            uint16 observationCardinality,
            uint16 observationCardinalityNext,
            bool unlocked
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PoolProtocol {
    UniswapV2,
    UniswapV3,
    AerodromeV2,
    AerodromeCL,
}

impl From<DexKind> for PoolProtocol {
    fn from(kind: DexKind) -> Self {
        match kind {
            DexKind::UniswapV2 => PoolProtocol::UniswapV2,
            DexKind::UniswapV3 => PoolProtocol::UniswapV3,
            DexKind::AerodromeV2 => PoolProtocol::AerodromeV2,
            DexKind::AerodromeCL => PoolProtocol::AerodromeCL,
        }
    }
}

impl From<PoolProtocol> for DexKind {
    fn from(protocol: PoolProtocol) -> Self {
        match protocol {
            PoolProtocol::UniswapV2 => DexKind::UniswapV2,
            PoolProtocol::UniswapV3 => DexKind::UniswapV3,
            PoolProtocol::AerodromeV2 => DexKind::AerodromeV2,
            PoolProtocol::AerodromeCL => DexKind::AerodromeCL,
        }
    }
}

/// Canonical pool identity with enforced `token0 < token1` ordering and protocol metadata.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PoolId {
    pub chain_id: u64,
    pub address: Address,
    pub protocol: PoolProtocol,
    pub token0: Address,
    pub token1: Address,
    pub fee_bps: Option<u32>,
    pub fee_tier: Option<u32>,
    pub stable: Option<bool>,
    pub tick_spacing: Option<i32>,
}

impl PoolId {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        chain_id: u64,
        address: Address,
        protocol: PoolProtocol,
        token0: Address,
        token1: Address,
        fee_bps: Option<u32>,
        fee_tier: Option<u32>,
        stable: Option<bool>,
        tick_spacing: Option<i32>,
    ) -> Result<Self> {
        if address == Address::ZERO {
            bail!("Pool address must be non-zero");
        }
        if token0 == Address::ZERO || token1 == Address::ZERO {
            bail!("Pool tokens must be non-zero");
        }
        if token0 >= token1 {
            bail!(
                "Canonical pool token ordering violated: token0 ({token0:?}) must be strictly less than token1 ({token1:?})"
            );
        }
        match protocol {
            PoolProtocol::UniswapV2 => {
                if fee_bps.is_none() {
                    bail!("UniswapV2 pool requires fee_bps");
                }
            }
            PoolProtocol::UniswapV3 => {
                if fee_tier.is_none() {
                    bail!("UniswapV3 pool requires fee_tier");
                }
            }
            PoolProtocol::AerodromeV2 => {
                if stable.is_none() {
                    bail!("AerodromeV2 pool requires stable flag");
                }
            }
            PoolProtocol::AerodromeCL => {
                if tick_spacing.unwrap_or(0) <= 0 {
                    bail!("AerodromeCL pool requires positive tick_spacing");
                }
            }
        }
        Ok(Self {
            chain_id,
            address,
            protocol,
            token0,
            token1,
            fee_bps,
            fee_tier,
            stable,
            tick_spacing,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProtocolPoolState {
    UniswapV2 {
        reserve0: u128,
        reserve1: u128,
        block_timestamp_last: u32,
    },
    AerodromeV2 {
        reserve0: u128,
        reserve1: u128,
        block_timestamp_last: u32,
        stable: bool,
    },
    UniswapV3 {
        sqrt_price_x96: U256,
        tick: i32,
        liquidity: u128,
        tick_liquidity_net: BTreeMap<i32, i128>,
    },
    AerodromeCL {
        sqrt_price_x96: U256,
        tick: i32,
        liquidity: u128,
        tick_spacing: i32,
        tick_liquidity_net: BTreeMap<i32, i128>,
    },
}

impl ProtocolPoolState {
    pub fn protocol(&self) -> PoolProtocol {
        match self {
            ProtocolPoolState::UniswapV2 { .. } => PoolProtocol::UniswapV2,
            ProtocolPoolState::AerodromeV2 { .. } => PoolProtocol::AerodromeV2,
            ProtocolPoolState::UniswapV3 { .. } => PoolProtocol::UniswapV3,
            ProtocolPoolState::AerodromeCL { .. } => PoolProtocol::AerodromeCL,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnavailableReason {
    Uninitialized,
    BlockGap {
        expected_block: u64,
        observed_block: u64,
    },
    OutOfOrderBlock {
        last_block: u64,
        observed_block: u64,
    },
    ParentHashMismatch {
        block_number: u64,
        expected_parent_hash: B256,
        observed_parent_hash: B256,
    },
    ReorgDetected {
        fork_block: u64,
    },
    ReorgHistoryExhausted {
        fork_block: u64,
        earliest_retained_block: Option<u64>,
    },
    MissingLogMetadata {
        detail: String,
    },
    RemovedLogWithoutReorg {
        block_number: u64,
        log_index: u64,
    },
    ProtocolTransitionError {
        detail: String,
    },
    RpcStateMismatch {
        block_number: u64,
        detail: String,
    },
    RpcReadFailed {
        block_number: u64,
        detail: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PoolAvailability {
    Available,
    Unavailable(UnavailableReason),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolRecord {
    pub id: PoolId,
    pub state: Option<ProtocolPoolState>,
    pub availability: PoolAvailability,
    pub last_updated_block: Option<u64>,
    pub last_updated_block_hash: Option<B256>,
    pub last_tx_index: Option<u64>,
    pub last_log_index: Option<u64>,
    pub update_count: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PoolEventKey {
    pub block_number: u64,
    pub tx_index: u64,
    pub log_index: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PoolEventKind {
    V2Sync {
        reserve0: u128,
        reserve1: u128,
    },
    AeroV2Sync {
        reserve0: U256,
        reserve1: U256,
    },
    ClSwap {
        amount0: I256,
        amount1: I256,
        sqrt_price_x96: U256,
        liquidity: u128,
        tick: i32,
    },
    ClMint {
        tick_lower: i32,
        tick_upper: i32,
        amount: u128,
    },
    ClBurn {
        tick_lower: i32,
        tick_upper: i32,
        amount: u128,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolLogEvent {
    pub key: PoolEventKey,
    pub block_hash: B256,
    pub pool_address: Address,
    pub kind: PoolEventKind,
}

/// Decodes a raw RPC log for a known pool protocol.
/// Returns `Ok(None)` for unrelated events on that pool (e.g. ERC20 Transfer/Approval, V2 Swap).
/// Fails closed if required block/tx/log metadata is missing, if `removed == true`, or if a
/// recognized pool-state event fails ABI decoding.
pub fn decode_pool_log(log: &Log, protocol: PoolProtocol) -> Result<Option<PoolLogEvent>> {
    let block_number = log
        .block_number
        .ok_or_else(|| anyhow::anyhow!("Log missing block_number"))?;
    let block_hash = log
        .block_hash
        .ok_or_else(|| anyhow::anyhow!("Log missing block_hash"))?;
    let tx_index = log
        .transaction_index
        .ok_or_else(|| anyhow::anyhow!("Log missing transaction_index"))?;
    let log_index = log
        .log_index
        .ok_or_else(|| anyhow::anyhow!("Log missing log_index"))?;
    if log.removed {
        bail!("Removed log encountered at block {block_number} log_index {log_index}");
    }

    let Some(topic0) = log.topic0() else {
        return Ok(None);
    };
    let key = PoolEventKey {
        block_number,
        tx_index,
        log_index,
    };
    let pool_address = log.address();

    let kind = match protocol {
        PoolProtocol::UniswapV2 => {
            if *topic0 == IUniswapV2PairState::Sync::SIGNATURE_HASH {
                let decoded = IUniswapV2PairState::Sync::decode_log(&log.inner, true)
                    .context("Failed to decode UniswapV2 Sync")?;
                PoolEventKind::V2Sync {
                    reserve0: decoded.reserve0.to::<u128>(),
                    reserve1: decoded.reserve1.to::<u128>(),
                }
            } else {
                return Ok(None);
            }
        }
        PoolProtocol::AerodromeV2 => {
            if *topic0 == IAerodromeV2PoolState::Sync::SIGNATURE_HASH {
                let decoded = IAerodromeV2PoolState::Sync::decode_log(&log.inner, true)
                    .context("Failed to decode AerodromeV2 Sync")?;
                PoolEventKind::AeroV2Sync {
                    reserve0: decoded.reserve0,
                    reserve1: decoded.reserve1,
                }
            } else {
                return Ok(None);
            }
        }
        PoolProtocol::UniswapV3 | PoolProtocol::AerodromeCL => {
            if *topic0 == IUniswapV3PoolState::Swap::SIGNATURE_HASH {
                let decoded = IUniswapV3PoolState::Swap::decode_log(&log.inner, true)
                    .context("Failed to decode CL Swap")?;
                PoolEventKind::ClSwap {
                    amount0: decoded.amount0,
                    amount1: decoded.amount1,
                    sqrt_price_x96: U256::from(decoded.sqrtPriceX96),
                    liquidity: decoded.liquidity,
                    tick: decoded.tick.as_i32(),
                }
            } else if *topic0 == IUniswapV3PoolState::Mint::SIGNATURE_HASH {
                let decoded = IUniswapV3PoolState::Mint::decode_log(&log.inner, true)
                    .context("Failed to decode CL Mint")?;
                PoolEventKind::ClMint {
                    tick_lower: decoded.tickLower.as_i32(),
                    tick_upper: decoded.tickUpper.as_i32(),
                    amount: decoded.amount,
                }
            } else if *topic0 == IUniswapV3PoolState::Burn::SIGNATURE_HASH {
                let decoded = IUniswapV3PoolState::Burn::decode_log(&log.inner, true)
                    .context("Failed to decode CL Burn")?;
                PoolEventKind::ClBurn {
                    tick_lower: decoded.tickLower.as_i32(),
                    tick_upper: decoded.tickUpper.as_i32(),
                    amount: decoded.amount,
                }
            } else {
                return Ok(None);
            }
        }
    };

    Ok(Some(PoolLogEvent {
        key,
        block_hash,
        pool_address,
        kind,
    }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockCursor {
    pub number: u64,
    pub hash: B256,
}

#[derive(Debug, Clone)]
struct CommittedBlockSnapshot {
    block_number: u64,
    block_hash: B256,
    parent_hash: B256,
    pre_block_records: HashMap<Address, PoolRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockApplyOutcome {
    Applied {
        block_number: u64,
        events_applied: usize,
        pools_updated: usize,
    },
    AlreadyApplied {
        block_number: u64,
    },
    ReorgRolledBack {
        fork_block: u64,
        rolled_back_blocks: Vec<u64>,
        reconcile_required: bool,
    },
    GapDetected {
        expected_block: u64,
        observed_block: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolValidationResult {
    pub pool: Address,
    pub block_number: u64,
    pub matched: bool,
    pub detail: String,
}

pub struct PoolStateStore {
    chain_id: u64,
    head: Option<BlockCursor>,
    pools: HashMap<Address, PoolRecord>,
    block_history: VecDeque<CommittedBlockSnapshot>,
    max_reorg_history: usize,
}

impl PoolStateStore {
    pub fn new(chain_id: u64) -> Self {
        Self::with_reorg_history(chain_id, DEFAULT_MAX_REORG_HISTORY)
    }

    pub fn with_reorg_history(chain_id: u64, max_reorg_history: usize) -> Self {
        Self {
            chain_id,
            head: None,
            pools: HashMap::new(),
            block_history: VecDeque::new(),
            max_reorg_history: max_reorg_history.max(1),
        }
    }

    pub fn chain_id(&self) -> u64 {
        self.chain_id
    }

    pub fn head(&self) -> Option<BlockCursor> {
        self.head
    }

    pub fn register_uninitialized_pool(&mut self, id: PoolId) -> Result<()> {
        if id.chain_id != self.chain_id {
            bail!(
                "Pool chain_id {} does not match store chain_id {}",
                id.chain_id,
                self.chain_id
            );
        }
        let addr = id.address;
        self.pools.insert(
            addr,
            PoolRecord {
                id,
                state: None,
                availability: PoolAvailability::Unavailable(UnavailableReason::Uninitialized),
                last_updated_block: None,
                last_updated_block_hash: None,
                last_tx_index: None,
                last_log_index: None,
                update_count: 0,
            },
        );
        Ok(())
    }

    pub fn initialize_pool(
        &mut self,
        id: PoolId,
        initial_state: ProtocolPoolState,
        at_block: u64,
        at_block_hash: B256,
    ) -> Result<()> {
        if id.chain_id != self.chain_id {
            bail!(
                "Pool chain_id {} does not match store chain_id {}",
                id.chain_id,
                self.chain_id
            );
        }
        if id.protocol != initial_state.protocol() {
            bail!(
                "PoolId protocol {:?} does not match initial state protocol {:?}",
                id.protocol,
                initial_state.protocol()
            );
        }
        let addr = id.address;
        self.pools.insert(
            addr,
            PoolRecord {
                id,
                state: Some(initial_state),
                availability: PoolAvailability::Available,
                last_updated_block: Some(at_block),
                last_updated_block_hash: Some(at_block_hash),
                last_tx_index: None,
                last_log_index: None,
                update_count: 0,
            },
        );
        if self.head.is_none() {
            self.head = Some(BlockCursor {
                number: at_block,
                hash: at_block_hash,
            });
        }
        Ok(())
    }

    pub fn get_record(&self, pool: &Address) -> Option<&PoolRecord> {
        self.pools.get(pool)
    }

    pub fn mark_pool_unavailable(&mut self, pool: &Address, reason: UnavailableReason) {
        if let Some(rec) = self.pools.get_mut(pool) {
            rec.availability = PoolAvailability::Unavailable(reason);
        }
    }

    /// Strict gate for opportunity detection: never returns an uninitialized, unavailable,
    /// or stale pool state.
    pub fn usable_pool_state(
        &self,
        pool: &Address,
        expected_block: u64,
    ) -> std::result::Result<&PoolRecord, UnavailableReason> {
        let Some(rec) = self.pools.get(pool) else {
            return Err(UnavailableReason::Uninitialized);
        };
        match &rec.availability {
            PoolAvailability::Unavailable(reason) => return Err(reason.clone()),
            PoolAvailability::Available => {}
        }
        if rec.state.is_none() {
            return Err(UnavailableReason::Uninitialized);
        }
        match rec.last_updated_block {
            Some(b) if b == expected_block => Ok(rec),
            Some(b) if b < expected_block => Err(UnavailableReason::BlockGap {
                expected_block,
                observed_block: b,
            }),
            Some(b) => Err(UnavailableReason::OutOfOrderBlock {
                last_block: b,
                observed_block: expected_block,
            }),
            None => Err(UnavailableReason::Uninitialized),
        }
    }

    pub fn usable_pools_at(&self, expected_block: u64) -> Vec<&PoolRecord> {
        self.pools
            .keys()
            .filter_map(|addr| self.usable_pool_state(addr, expected_block).ok())
            .collect()
    }

    /// Applies all logs for `block_number` atomically at the block boundary.
    /// Logs may be provided in any order; they are sorted canonically by `(block_number, tx_index, log_index)`.
    pub fn apply_block_logs(
        &mut self,
        block_number: u64,
        block_hash: B256,
        parent_hash: B256,
        mut raw_logs: Vec<PoolLogEvent>,
    ) -> Result<BlockApplyOutcome> {
        // 1. Check block continuity / reorg against current head
        if let Some(prev) = self.head {
            if block_number > prev.number + 1 {
                let reason = UnavailableReason::BlockGap {
                    expected_block: prev.number + 1,
                    observed_block: block_number,
                };
                for rec in self.pools.values_mut() {
                    if matches!(rec.availability, PoolAvailability::Available) {
                        rec.availability = PoolAvailability::Unavailable(reason.clone());
                    }
                }
                return Ok(BlockApplyOutcome::GapDetected {
                    expected_block: prev.number + 1,
                    observed_block: block_number,
                });
            }

            if block_number == prev.number + 1 && parent_hash != prev.hash {
                // Previous head block was orphaned; roll back at least `prev.number`.
                let (rolled_back, exhausted) = self.rollback_from_block(prev.number);
                return Ok(BlockApplyOutcome::ReorgRolledBack {
                    fork_block: prev.number,
                    rolled_back_blocks: rolled_back,
                    reconcile_required: exhausted || self.head.is_none_or(|h| h.hash != parent_hash),
                });
            }

            if block_number <= prev.number {
                if let Some(existing) = self
                    .block_history
                    .iter()
                    .find(|b| b.block_number == block_number)
                {
                    if existing.block_hash == block_hash {
                        return Ok(BlockApplyOutcome::AlreadyApplied { block_number });
                    }
                } else if block_number == prev.number && prev.hash == block_hash {
                    return Ok(BlockApplyOutcome::AlreadyApplied { block_number });
                }

                // A previously observed block height arrived with a different hash -> reorg!
                let (rolled_back, exhausted) = self.rollback_from_block(block_number);
                let parent_matches = !exhausted
                    && self
                        .head
                        .is_some_and(|new_head| new_head.number + 1 == block_number && new_head.hash == parent_hash);
                return Ok(BlockApplyOutcome::ReorgRolledBack {
                    fork_block: block_number,
                    rolled_back_blocks: rolled_back,
                    reconcile_required: !parent_matches,
                });
            }
        }

        // 2. Canonical ordering by (block_number, tx_index, log_index)
        raw_logs.sort_by_key(|ev| ev.key);

        // 3. Validate log block metadata and deduplicate identical event keys
        let mut deduped_logs: Vec<PoolLogEvent> = Vec::with_capacity(raw_logs.len());
        for ev in raw_logs {
            if ev.key.block_number != block_number || ev.block_hash != block_hash {
                let reason = UnavailableReason::MissingLogMetadata {
                    detail: format!(
                        "Log block mismatch: expected ({block_number}, {block_hash:?}), got ({}, {:?})",
                        ev.key.block_number, ev.block_hash
                    ),
                };
                self.mark_pool_unavailable(&ev.pool_address, reason.clone());
                bail!("Log block metadata mismatch for pool {:?}", ev.pool_address);
            }
            if let Some(last) = deduped_logs.last() {
                if last.key == ev.key && last.pool_address == ev.pool_address {
                    if last.kind == ev.kind {
                        continue;
                    }
                    self.mark_pool_unavailable(
                        &ev.pool_address,
                        UnavailableReason::ProtocolTransitionError {
                            detail: format!("Conflicting duplicate event key {:?}", ev.key),
                        },
                    );
                    bail!("Conflicting duplicate event key {:?}", ev.key);
                }
            }
            deduped_logs.push(ev);
        }

        // 4. Snapshot pre-block state of all currently known pools for atomic commit & reorg rollback
        let pre_block_records = self.pools.clone();
        let mut staged_pools = self.pools.clone();
        let mut touched_pools = std::collections::HashSet::new();
        let mut applied_events = 0usize;

        for ev in &deduped_logs {
            let Some(rec) = staged_pools.get_mut(&ev.pool_address) else {
                continue;
            };
            if !matches!(rec.availability, PoolAvailability::Available) {
                continue;
            }
            if let Err(err) = apply_event_to_record(rec, ev) {
                rec.availability = PoolAvailability::Unavailable(
                    UnavailableReason::ProtocolTransitionError {
                        detail: err.to_string(),
                    },
                );
            } else {
                touched_pools.insert(ev.pool_address);
                applied_events += 1;
            }
        }

        // Advance reconciled block cursor for all Available pools (including pools with 0 events in this block).
        for rec in staged_pools.values_mut() {
            if matches!(rec.availability, PoolAvailability::Available) {
                rec.last_updated_block = Some(block_number);
                rec.last_updated_block_hash = Some(block_hash);
            }
        }

        // 5. Commit atomically
        self.pools = staged_pools;
        self.head = Some(BlockCursor {
            number: block_number,
            hash: block_hash,
        });
        self.block_history.push_back(CommittedBlockSnapshot {
            block_number,
            block_hash,
            parent_hash,
            pre_block_records,
        });
        while self.block_history.len() > self.max_reorg_history {
            self.block_history.pop_front();
        }

        Ok(BlockApplyOutcome::Applied {
            block_number,
            events_applied: applied_events,
            pools_updated: touched_pools.len(),
        })
    }

    fn rollback_from_block(&mut self, fork_block: u64) -> (Vec<u64>, bool) {
        let earliest = self.block_history.front().map(|b| b.block_number);
        let history_covers_fork = earliest.is_some_and(|e| e <= fork_block);

        let mut rolled_back = Vec::new();
        let mut restored_records: Option<HashMap<Address, PoolRecord>> = None;
        let mut restored_parent_hash: Option<B256> = None;

        while let Some(back) = self.block_history.back() {
            if back.block_number < fork_block {
                break;
            }
            let popped = self.block_history.pop_back().expect("checked back()");
            rolled_back.push(popped.block_number);
            restored_records = Some(popped.pre_block_records);
            restored_parent_hash = Some(popped.parent_hash);
        }

        if !history_covers_fork || restored_records.is_none() {
            let reason = UnavailableReason::ReorgHistoryExhausted {
                fork_block,
                earliest_retained_block: earliest,
            };
            for rec in self.pools.values_mut() {
                rec.availability = PoolAvailability::Unavailable(reason.clone());
            }
            self.head = None;
            return (rolled_back, true);
        }

        let new_head = if let Some(prev) = self.block_history.back() {
            Some(BlockCursor {
                number: prev.block_number,
                hash: prev.block_hash,
            })
        } else {
            restored_parent_hash.and_then(|ph| {
                fork_block.checked_sub(1).map(|n| BlockCursor {
                    number: n,
                    hash: ph,
                })
            })
        };

        self.pools = restored_records.expect("checked is_some");
        self.head = new_head;
        (rolled_back, false)
    }

    /// Validates a tracked pool's reconstructed state against an independent RPC read at `block_number`.
    /// Marks the pool `Unavailable` if the RPC read fails or if any state field mismatches.
    pub async fn validate_pool_against_rpc<P, T>(
        &mut self,
        provider: &P,
        pool: Address,
        block_number: u64,
    ) -> Result<PoolValidationResult>
    where
        P: Provider<T>,
        T: Transport + Clone,
    {
        let rec = self
            .pools
            .get(&pool)
            .cloned()
            .with_context(|| format!("Pool {pool:?} is not registered"))?;
        let Some(local_state) = rec.state else {
            return Ok(PoolValidationResult {
                pool,
                block_number,
                matched: false,
                detail: "Pool is uninitialized".to_string(),
            });
        };

        let block_id = BlockId::number(block_number);
        let rpc_state = match fetch_pool_state_at_block(provider, &rec.id, block_id).await {
            Ok(s) => s,
            Err(e) => {
                let detail = e.to_string();
                self.mark_pool_unavailable(
                    &pool,
                    UnavailableReason::RpcReadFailed {
                        block_number,
                        detail: detail.clone(),
                    },
                );
                return Ok(PoolValidationResult {
                    pool,
                    block_number,
                    matched: false,
                    detail: format!("RPC read failed: {detail}"),
                });
            }
        };

        let mismatch = compare_pool_states(&local_state, &rpc_state);
        if let Some(diff) = mismatch {
            self.mark_pool_unavailable(
                &pool,
                UnavailableReason::RpcStateMismatch {
                    block_number,
                    detail: diff.clone(),
                },
            );
            Ok(PoolValidationResult {
                pool,
                block_number,
                matched: false,
                detail: diff,
            })
        } else {
            Ok(PoolValidationResult {
                pool,
                block_number,
                matched: true,
                detail: "OK".to_string(),
            })
        }
    }
}

fn apply_event_to_record(rec: &mut PoolRecord, ev: &PoolLogEvent) -> Result<()> {
    let state = rec
        .state
        .as_mut()
        .context("Cannot apply event to uninitialized pool")?;

    match (state, &ev.kind) {
        (
            ProtocolPoolState::UniswapV2 { reserve0, reserve1, .. },
            PoolEventKind::V2Sync {
                reserve0: r0,
                reserve1: r1,
            },
        ) => {
            *reserve0 = *r0;
            *reserve1 = *r1;
        }
        (
            ProtocolPoolState::AerodromeV2 { reserve0, reserve1, .. },
            PoolEventKind::AeroV2Sync {
                reserve0: r0,
                reserve1: r1,
            },
        ) => {
            *reserve0 = u128::try_from(*r0).context("AerodromeV2 reserve0 overflows u128")?;
            *reserve1 = u128::try_from(*r1).context("AerodromeV2 reserve1 overflows u128")?;
        }
        (
            ProtocolPoolState::UniswapV3 {
                sqrt_price_x96,
                tick,
                liquidity,
                ..
            }
            | ProtocolPoolState::AerodromeCL {
                sqrt_price_x96,
                tick,
                liquidity,
                ..
            },
            PoolEventKind::ClSwap {
                sqrt_price_x96: new_sqrt,
                liquidity: new_liq,
                tick: new_tick,
                ..
            },
        ) => {
            *sqrt_price_x96 = *new_sqrt;
            *liquidity = *new_liq;
            *tick = *new_tick;
        }
        (
            ProtocolPoolState::UniswapV3 {
                tick,
                liquidity,
                tick_liquidity_net,
                ..
            }
            | ProtocolPoolState::AerodromeCL {
                tick,
                liquidity,
                tick_liquidity_net,
                ..
            },
            PoolEventKind::ClMint {
                tick_lower,
                tick_upper,
                amount,
            },
        ) => {
            if *tick_lower >= *tick_upper {
                bail!("Invalid Mint tick range [{tick_lower}, {tick_upper})");
            }
            let amt_i128 = i128::try_from(*amount).context("Mint amount overflows i128")?;
            let lower_entry = tick_liquidity_net.entry(*tick_lower).or_insert(0);
            *lower_entry = lower_entry
                .checked_add(amt_i128)
                .context("tickLower liquidityNet overflow")?;
            let upper_entry = tick_liquidity_net.entry(*tick_upper).or_insert(0);
            *upper_entry = upper_entry
                .checked_sub(amt_i128)
                .context("tickUpper liquidityNet underflow")?;
            if *tick >= *tick_lower && *tick < *tick_upper {
                *liquidity = liquidity
                    .checked_add(*amount)
                    .context("Active CL liquidity overflow on Mint")?;
            }
        }
        (
            ProtocolPoolState::UniswapV3 {
                tick,
                liquidity,
                tick_liquidity_net,
                ..
            }
            | ProtocolPoolState::AerodromeCL {
                tick,
                liquidity,
                tick_liquidity_net,
                ..
            },
            PoolEventKind::ClBurn {
                tick_lower,
                tick_upper,
                amount,
            },
        ) => {
            if *tick_lower >= *tick_upper {
                bail!("Invalid Burn tick range [{tick_lower}, {tick_upper})");
            }
            let amt_i128 = i128::try_from(*amount).context("Burn amount overflows i128")?;
            let lower_entry = tick_liquidity_net.entry(*tick_lower).or_insert(0);
            *lower_entry = lower_entry
                .checked_sub(amt_i128)
                .context("tickLower liquidityNet underflow")?;
            let upper_entry = tick_liquidity_net.entry(*tick_upper).or_insert(0);
            *upper_entry = upper_entry
                .checked_add(amt_i128)
                .context("tickUpper liquidityNet overflow")?;
            if *tick >= *tick_lower && *tick < *tick_upper {
                *liquidity = liquidity
                    .checked_sub(*amount)
                    .context("Active CL liquidity underflow on Burn")?;
            }
        }
        (st, kind) => {
            bail!(
                "Protocol mismatch: pool state {:?} cannot apply event {:?}",
                st.protocol(),
                kind
            );
        }
    }

    rec.last_tx_index = Some(ev.key.tx_index);
    rec.last_log_index = Some(ev.key.log_index);
    rec.update_count = rec.update_count.saturating_add(1);
    Ok(())
}

pub async fn fetch_pool_state_at_block<P, T>(
    provider: &P,
    id: &PoolId,
    block_id: BlockId,
) -> Result<ProtocolPoolState>
where
    P: Provider<T>,
    T: Transport + Clone,
{
    match id.protocol {
        PoolProtocol::UniswapV2 => {
            let contract = IUniswapV2PairState::new(id.address, provider);
            let res = contract
                .getReserves()
                .block(block_id)
                .call()
                .await
                .context("UniswapV2 getReserves call failed")?;
            Ok(ProtocolPoolState::UniswapV2 {
                reserve0: res.reserve0.to::<u128>(),
                reserve1: res.reserve1.to::<u128>(),
                block_timestamp_last: res.blockTimestampLast,
            })
        }
        PoolProtocol::AerodromeV2 => {
            let contract = IAerodromeV2PoolState::new(id.address, provider);
            let res = contract
                .getReserves()
                .block(block_id)
                .call()
                .await
                .context("AerodromeV2 getReserves call failed")?;
            let ts: u32 = res
                .blockTimestampLast
                .try_into()
                .context("AerodromeV2 blockTimestampLast overflows u32")?;
            Ok(ProtocolPoolState::AerodromeV2 {
                reserve0: u128::try_from(res.reserve0).context("AerodromeV2 reserve0 overflows u128")?,
                reserve1: u128::try_from(res.reserve1).context("AerodromeV2 reserve1 overflows u128")?,
                block_timestamp_last: ts,
                stable: id.stable.unwrap_or(false),
            })
        }
        PoolProtocol::UniswapV3 => {
            let contract = IUniswapV3PoolState::new(id.address, provider);
            let slot0 = contract
                .slot0()
                .block(block_id)
                .call()
                .await
                .context("UniswapV3 slot0 call failed")?;
            let liq = contract
                .liquidity()
                .block(block_id)
                .call()
                .await
                .context("UniswapV3 liquidity call failed")?;
            Ok(ProtocolPoolState::UniswapV3 {
                sqrt_price_x96: U256::from(slot0.sqrtPriceX96),
                tick: slot0.tick.as_i32(),
                liquidity: liq._0,
                tick_liquidity_net: BTreeMap::new(),
            })
        }
        PoolProtocol::AerodromeCL => {
            let contract = IAerodromeCLPoolState::new(id.address, provider);
            let slot0 = contract
                .slot0()
                .block(block_id)
                .call()
                .await
                .context("AerodromeCL slot0 call failed")?;
            let liq = contract
                .liquidity()
                .block(block_id)
                .call()
                .await
                .context("AerodromeCL liquidity call failed")?;
            Ok(ProtocolPoolState::AerodromeCL {
                sqrt_price_x96: U256::from(slot0.sqrtPriceX96),
                tick: slot0.tick.as_i32(),
                liquidity: liq._0,
                tick_spacing: id.tick_spacing.unwrap_or(1),
                tick_liquidity_net: BTreeMap::new(),
            })
        }
    }
}

pub fn compare_pool_states(local: &ProtocolPoolState, rpc: &ProtocolPoolState) -> Option<String> {
    match (local, rpc) {
        (
            ProtocolPoolState::UniswapV2 {
                reserve0: l0,
                reserve1: l1,
                ..
            },
            ProtocolPoolState::UniswapV2 {
                reserve0: r0,
                reserve1: r1,
                ..
            },
        )
        | (
            ProtocolPoolState::AerodromeV2 {
                reserve0: l0,
                reserve1: l1,
                ..
            },
            ProtocolPoolState::AerodromeV2 {
                reserve0: r0,
                reserve1: r1,
                ..
            },
        ) => {
            if l0 != r0 || l1 != r1 {
                Some(format!(
                    "Reserve mismatch: local=({l0}, {l1}) vs rpc=({r0}, {r1})"
                ))
            } else {
                None
            }
        }
        (
            ProtocolPoolState::UniswapV3 {
                sqrt_price_x96: ls,
                tick: lt,
                liquidity: ll,
                ..
            },
            ProtocolPoolState::UniswapV3 {
                sqrt_price_x96: rs,
                tick: rt,
                liquidity: rl,
                ..
            },
        )
        | (
            ProtocolPoolState::AerodromeCL {
                sqrt_price_x96: ls,
                tick: lt,
                liquidity: ll,
                ..
            },
            ProtocolPoolState::AerodromeCL {
                sqrt_price_x96: rs,
                tick: rt,
                liquidity: rl,
                ..
            },
        ) => {
            if ls != rs || lt != rt || ll != rl {
                Some(format!(
                    "CL state mismatch: local=(sqrt={ls}, tick={lt}, liq={ll}) vs rpc=(sqrt={rs}, tick={rt}, liq={rl})"
                ))
            } else {
                None
            }
        }
        _ => Some(format!(
            "Protocol mismatch: local={:?} vs rpc={:?}",
            local.protocol(),
            rpc.protocol()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{aliases::I24, keccak256, LogData, U160};
    use alloy::sol_types::SolValue;

    fn addr(byte: u8) -> Address {
        Address::repeat_byte(byte)
    }

    fn hash(byte: u8) -> B256 {
        B256::repeat_byte(byte)
    }

    fn v2_pool_id() -> PoolId {
        PoolId::new(
            8453,
            addr(0x10),
            PoolProtocol::UniswapV2,
            addr(0x01),
            addr(0x02),
            Some(30),
            None,
            None,
            None,
        )
        .unwrap()
    }

    fn aero_v2_pool_id() -> PoolId {
        PoolId::new(
            8453,
            addr(0x20),
            PoolProtocol::AerodromeV2,
            addr(0x01),
            addr(0x02),
            Some(5),
            None,
            Some(false),
            None,
        )
        .unwrap()
    }

    fn v3_pool_id() -> PoolId {
        PoolId::new(
            8453,
            addr(0x30),
            PoolProtocol::UniswapV3,
            addr(0x01),
            addr(0x02),
            None,
            Some(500),
            None,
            None,
        )
        .unwrap()
    }

    #[test]
    fn test_canonical_pool_identity_enforces_token_ordering() {
        let err = PoolId::new(
            8453,
            addr(0x10),
            PoolProtocol::UniswapV2,
            addr(0x02),
            addr(0x01),
            Some(30),
            None,
            None,
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("token0"));
        assert!(v2_pool_id().token0 < v2_pool_id().token1);
    }

    #[test]
    fn test_canonical_event_signatures_and_decoding() {
        assert_eq!(
            IUniswapV2PairState::Sync::SIGNATURE_HASH,
            keccak256("Sync(uint112,uint112)")
        );
        assert_eq!(
            IAerodromeV2PoolState::Sync::SIGNATURE_HASH,
            keccak256("Sync(uint256,uint256)")
        );
        assert_eq!(
            IUniswapV3PoolState::Swap::SIGNATURE_HASH,
            keccak256("Swap(address,address,int256,int256,uint160,uint128,int24)")
        );
        assert_eq!(
            IUniswapV3PoolState::Mint::SIGNATURE_HASH,
            keccak256("Mint(address,address,int24,int24,uint128,uint256,uint256)")
        );
        assert_eq!(
            IUniswapV3PoolState::Burn::SIGNATURE_HASH,
            keccak256("Burn(address,int24,int24,uint128,uint256,uint256)")
        );

        let sync_data = (U256::from(12345_u64), U256::from(67890_u64)).abi_encode();
        let rpc_log = Log {
            inner: alloy::primitives::Log {
                address: addr(0x20),
                data: LogData::new_unchecked(
                    vec![IAerodromeV2PoolState::Sync::SIGNATURE_HASH],
                    sync_data.into(),
                ),
            },
            block_hash: Some(hash(0xaa)),
            block_number: Some(100),
            block_timestamp: None,
            transaction_hash: Some(hash(0xbb)),
            transaction_index: Some(2),
            log_index: Some(7),
            removed: false,
        };
        let decoded = decode_pool_log(&rpc_log, PoolProtocol::AerodromeV2)
            .unwrap()
            .unwrap();
        assert_eq!(
            decoded.key,
            PoolEventKey {
                block_number: 100,
                tx_index: 2,
                log_index: 7
            }
        );
        assert_eq!(
            decoded.kind,
            PoolEventKind::AeroV2Sync {
                reserve0: U256::from(12345_u64),
                reserve1: U256::from(67890_u64)
            }
        );
    }

    #[test]
    fn test_multi_event_ordering_within_block_and_cl_mint_burn_transitions() {
        let mut store = PoolStateStore::new(8453);
        let v3 = v3_pool_id();
        let v3_addr = v3.address;
        store
            .initialize_pool(
                v3,
                ProtocolPoolState::UniswapV3 {
                    sqrt_price_x96: U256::from(1000_u64),
                    tick: 10,
                    liquidity: 500,
                    tick_liquidity_net: BTreeMap::new(),
                },
                100,
                hash(100),
            )
            .unwrap();

        // Provide events out of canonical order:
        // 1) tx=2, log=5: Burn 100 in-range [0, 20) -> liq becomes 900 - 100 = 800
        // 2) tx=1, log=1: Mint 200 out-of-range [50, 60) -> active liq stays 700
        // 3) tx=0, log=3: Swap moves tick to 15, liq to 700
        // 4) tx=1, log=2: Mint 200 in-range [0, 20) -> liq becomes 700 + 200 = 900
        let events = vec![
            PoolLogEvent {
                key: PoolEventKey {
                    block_number: 101,
                    tx_index: 2,
                    log_index: 5,
                },
                block_hash: hash(101),
                pool_address: v3_addr,
                kind: PoolEventKind::ClBurn {
                    tick_lower: 0,
                    tick_upper: 20,
                    amount: 100,
                },
            },
            PoolLogEvent {
                key: PoolEventKey {
                    block_number: 101,
                    tx_index: 1,
                    log_index: 1,
                },
                block_hash: hash(101),
                pool_address: v3_addr,
                kind: PoolEventKind::ClMint {
                    tick_lower: 50,
                    tick_upper: 60,
                    amount: 200,
                },
            },
            PoolLogEvent {
                key: PoolEventKey {
                    block_number: 101,
                    tx_index: 0,
                    log_index: 3,
                },
                block_hash: hash(101),
                pool_address: v3_addr,
                kind: PoolEventKind::ClSwap {
                    amount0: I256::ZERO,
                    amount1: I256::ZERO,
                    sqrt_price_x96: U256::from(2000_u64),
                    liquidity: 700,
                    tick: 15,
                },
            },
            PoolLogEvent {
                key: PoolEventKey {
                    block_number: 101,
                    tx_index: 1,
                    log_index: 2,
                },
                block_hash: hash(101),
                pool_address: v3_addr,
                kind: PoolEventKind::ClMint {
                    tick_lower: 0,
                    tick_upper: 20,
                    amount: 200,
                },
            },
        ];

        let outcome = store
            .apply_block_logs(101, hash(101), hash(100), events)
            .unwrap();
        assert_eq!(
            outcome,
            BlockApplyOutcome::Applied {
                block_number: 101,
                events_applied: 4,
                pools_updated: 1,
            }
        );

        let rec = store.usable_pool_state(&v3_addr, 101).unwrap();
        match rec.state.as_ref().unwrap() {
            ProtocolPoolState::UniswapV3 {
                sqrt_price_x96,
                tick,
                liquidity,
                tick_liquidity_net,
            } => {
                assert_eq!(*sqrt_price_x96, U256::from(2000_u64));
                assert_eq!(*tick, 15);
                assert_eq!(*liquidity, 800);
                assert_eq!(tick_liquidity_net.get(&0), Some(&100));
                assert_eq!(tick_liquidity_net.get(&20), Some(&-100));
                assert_eq!(tick_liquidity_net.get(&50), Some(&200));
            }
            other => panic!("unexpected state: {other:?}"),
        }

        // Stale block query must fail closed!
        assert_eq!(
            store.usable_pool_state(&v3_addr, 102).unwrap_err(),
            UnavailableReason::BlockGap {
                expected_block: 102,
                observed_block: 101
            }
        );
    }

    #[test]
    fn test_block_gap_marks_pools_unavailable_and_prevents_detector_entry() {
        let mut store = PoolStateStore::new(8453);
        let v2 = v2_pool_id();
        let v2_addr = v2.address;
        store
            .initialize_pool(
                v2,
                ProtocolPoolState::UniswapV2 {
                    reserve0: 100,
                    reserve1: 200,
                    block_timestamp_last: 1,
                },
                100,
                hash(100),
            )
            .unwrap();

        let outcome = store
            .apply_block_logs(102, hash(102), hash(101), vec![])
            .unwrap();
        assert_eq!(
            outcome,
            BlockApplyOutcome::GapDetected {
                expected_block: 101,
                observed_block: 102
            }
        );
        assert_eq!(
            store.usable_pool_state(&v2_addr, 100).unwrap_err(),
            UnavailableReason::BlockGap {
                expected_block: 101,
                observed_block: 102
            }
        );
        assert!(store.usable_pools_at(102).is_empty());
    }

    #[test]
    fn test_reorg_rollback_and_replay_restores_canonical_state() {
        let mut store = PoolStateStore::new(8453);
        let aero = aero_v2_pool_id();
        let aero_addr = aero.address;
        store
            .initialize_pool(
                aero,
                ProtocolPoolState::AerodromeV2 {
                    reserve0: 1000,
                    reserve1: 2000,
                    block_timestamp_last: 10,
                    stable: false,
                },
                100,
                hash(100),
            )
            .unwrap();

        // Block 101 (canonical)
        store
            .apply_block_logs(
                101,
                hash(101),
                hash(100),
                vec![PoolLogEvent {
                    key: PoolEventKey {
                        block_number: 101,
                        tx_index: 0,
                        log_index: 0,
                    },
                    block_hash: hash(101),
                    pool_address: aero_addr,
                    kind: PoolEventKind::AeroV2Sync {
                        reserve0: U256::from(1100_u64),
                        reserve1: U256::from(1900_u64),
                    },
                }],
            )
            .unwrap();

        // Block 102 on fork A
        store
            .apply_block_logs(
                102,
                hash(102),
                hash(101),
                vec![PoolLogEvent {
                    key: PoolEventKey {
                        block_number: 102,
                        tx_index: 0,
                        log_index: 0,
                    },
                    block_hash: hash(102),
                    pool_address: aero_addr,
                    kind: PoolEventKind::AeroV2Sync {
                        reserve0: U256::from(1500_u64),
                        reserve1: U256::from(1500_u64),
                    },
                }],
            )
            .unwrap();

        // Reorg at block 102: fork B hash_b(202) with parent hash(101)
        let fork_b_hash = hash(202);
        let outcome = store
            .apply_block_logs(102, fork_b_hash, hash(101), vec![])
            .unwrap();
        assert_eq!(
            outcome,
            BlockApplyOutcome::ReorgRolledBack {
                fork_block: 102,
                rolled_back_blocks: vec![102],
                reconcile_required: false,
            }
        );
        // State must have rolled back to block 101!
        assert_eq!(store.head().unwrap().number, 101);
        assert_eq!(
            store.usable_pool_state(&aero_addr, 101).unwrap().state,
            Some(ProtocolPoolState::AerodromeV2 {
                reserve0: 1100,
                reserve1: 1900,
                block_timestamp_last: 10,
                stable: false,
            })
        );

        // Replay block 102 on fork B
        let replay = store
            .apply_block_logs(
                102,
                fork_b_hash,
                hash(101),
                vec![PoolLogEvent {
                    key: PoolEventKey {
                        block_number: 102,
                        tx_index: 0,
                        log_index: 0,
                    },
                    block_hash: fork_b_hash,
                    pool_address: aero_addr,
                    kind: PoolEventKind::AeroV2Sync {
                        reserve0: U256::from(1200_u64),
                        reserve1: U256::from(1800_u64),
                    },
                }],
            )
            .unwrap();
        assert_eq!(
            replay,
            BlockApplyOutcome::Applied {
                block_number: 102,
                events_applied: 1,
                pools_updated: 1,
            }
        );
        assert_eq!(
            store.usable_pool_state(&aero_addr, 102).unwrap().state,
            Some(ProtocolPoolState::AerodromeV2 {
                reserve0: 1200,
                reserve1: 1800,
                block_timestamp_last: 10,
                stable: false,
            })
        );
    }

    #[test]
    fn test_compare_pool_states_detects_mismatch_and_matches_equal() {
        let local = ProtocolPoolState::AerodromeCL {
            sqrt_price_x96: U256::from(123456_u64),
            tick: -42,
            liquidity: 9999,
            tick_spacing: 100,
            tick_liquidity_net: BTreeMap::new(),
        };
        let rpc_same = ProtocolPoolState::AerodromeCL {
            sqrt_price_x96: U256::from(123456_u64),
            tick: -42,
            liquidity: 9999,
            tick_spacing: 100,
            tick_liquidity_net: BTreeMap::new(),
        };
        let rpc_diff = ProtocolPoolState::AerodromeCL {
            sqrt_price_x96: U256::from(123457_u64),
            tick: -42,
            liquidity: 9999,
            tick_spacing: 100,
            tick_liquidity_net: BTreeMap::new(),
        };
        assert!(compare_pool_states(&local, &rpc_same).is_none());
        assert!(compare_pool_states(&local, &rpc_diff)
            .unwrap()
            .contains("CL state mismatch"));

        // Ensure I24/U160 types compile cleanly with sol! bindings
        let _ = (I24::ZERO, U160::ZERO);
    }

    #[test]
    fn test_reorg_history_exhausted_marks_pools_unavailable() {
        let mut store = PoolStateStore::with_reorg_history(8453, 2);
        let v2 = v2_pool_id();
        let v2_addr = v2.address;
        store
            .initialize_pool(
                v2,
                ProtocolPoolState::UniswapV2 {
                    reserve0: 100,
                    reserve1: 200,
                    block_timestamp_last: 1,
                },
                100,
                hash(100),
            )
            .unwrap();

        for b in 101..=103 {
            store.apply_block_logs(b, hash(b as u8), hash((b - 1) as u8), vec![]).unwrap();
        }

        // Reorg at block 101 is older than max_reorg_history=2 (retains 102, 103 only).
        let outcome = store
            .apply_block_logs(101, hash(201), hash(100), vec![])
            .unwrap();
        assert!(matches!(
            outcome,
            BlockApplyOutcome::ReorgRolledBack {
                fork_block: 101,
                reconcile_required: true,
                ..
            }
        ));
        assert!(matches!(
            store.usable_pool_state(&v2_addr, 101),
            Err(UnavailableReason::ReorgHistoryExhausted { fork_block: 101, .. })
        ));
    }

    #[test]
    fn test_transition_error_marks_pool_unavailable_without_partial_commit() {
        let mut store = PoolStateStore::new(8453);
        let v2 = v2_pool_id();
        let v2_addr = v2.address;
        store
            .initialize_pool(
                v2,
                ProtocolPoolState::UniswapV2 {
                    reserve0: 100,
                    reserve1: 200,
                    block_timestamp_last: 1,
                },
                100,
                hash(100),
            )
            .unwrap();

        // Wrong protocol event (AeroV2Sync on UniswapV2 pool) in block 101
        let outcome = store
            .apply_block_logs(
                101,
                hash(101),
                hash(100),
                vec![PoolLogEvent {
                    key: PoolEventKey {
                        block_number: 101,
                        tx_index: 0,
                        log_index: 0,
                    },
                    block_hash: hash(101),
                    pool_address: v2_addr,
                    kind: PoolEventKind::AeroV2Sync {
                        reserve0: U256::from(500_u64),
                        reserve1: U256::from(500_u64),
                    },
                }],
            )
            .unwrap();
        assert_eq!(
            outcome,
            BlockApplyOutcome::Applied {
                block_number: 101,
                events_applied: 0,
                pools_updated: 0,
            }
        );
        assert!(matches!(
            store.usable_pool_state(&v2_addr, 101),
            Err(UnavailableReason::ProtocolTransitionError { .. })
        ));
    }

    #[test]
    fn test_decode_pool_log_rejects_removed_or_missing_metadata() {
        let sync_data = (U256::from(100_u64), U256::from(200_u64)).abi_encode();
        let removed_log = Log {
            inner: alloy::primitives::Log {
                address: addr(0x20),
                data: LogData::new_unchecked(
                    vec![IAerodromeV2PoolState::Sync::SIGNATURE_HASH],
                    sync_data.clone().into(),
                ),
            },
            block_hash: Some(hash(0xaa)),
            block_number: Some(100),
            block_timestamp: None,
            transaction_hash: Some(hash(0xbb)),
            transaction_index: Some(0),
            log_index: Some(0),
            removed: true,
        };
        assert!(decode_pool_log(&removed_log, PoolProtocol::AerodromeV2).is_err());

        let missing_idx_log = Log {
            inner: alloy::primitives::Log {
                address: addr(0x20),
                data: LogData::new_unchecked(
                    vec![IAerodromeV2PoolState::Sync::SIGNATURE_HASH],
                    sync_data.into(),
                ),
            },
            block_hash: Some(hash(0xaa)),
            block_number: Some(100),
            block_timestamp: None,
            transaction_hash: Some(hash(0xbb)),
            transaction_index: None,
            log_index: Some(0),
            removed: false,
        };
        assert!(decode_pool_log(&missing_idx_log, PoolProtocol::AerodromeV2).is_err());
    }
}
