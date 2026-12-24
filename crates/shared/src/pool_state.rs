use crate::types::DexKind;
use alloy::eips::BlockId;
use alloy::primitives::{aliases::I24, Address, B256, I256, U256};
use alloy::providers::Provider;
use alloy::rpc::types::Log;
use alloy::sol;
use alloy::sol_types::{SolCall, SolEvent, SolValue};
use alloy::transports::Transport;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};

pub const DEFAULT_MAX_REORG_HISTORY: usize = 64;
pub const BASE_MULTICALL3_ADDRESS: &str = "0xcA11bde05977b3631167028862bE2a173976CA11";
pub const MIN_CL_TICK: i32 = -887_272;
pub const MAX_CL_TICK: i32 = 887_272;
const MULTICALL_TICK_CHUNK_SIZE: usize = 500;

sol! {
    #[sol(rpc)]
    interface IMulticall3State {
        struct Call3 {
            address target;
            bool allowFailure;
            bytes callData;
        }
        struct Result {
            bool success;
            bytes returnData;
        }
        function aggregate3(Call3[] calldata calls) external payable returns (Result[] memory returnData);
    }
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
        function tickSpacing() external view returns (int24);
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
        function tickBitmap(int16 wordPosition) external view returns (uint256);
        function ticks(int24 tick) external view returns (
            uint128 liquidityGross,
            int128 liquidityNet,
            uint256 feeGrowthOutside0X128,
            uint256 feeGrowthOutside1X128,
            int56 tickCumulativeOutside,
            uint160 secondsPerLiquidityOutsideX128,
            uint32 secondsOutside,
            bool initialized
        );
    }

    // Canonical Aerodrome Slipstream CLPool views (6-tuple slot0 without feeProtocol, 10-tuple ticks)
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
        function tickBitmap(int16 wordPosition) external view returns (uint256);
        function ticks(int24 tick) external view returns (
            uint128 liquidityGross,
            int128 liquidityNet,
            int128 stakedLiquidityNet,
            uint256 feeGrowthOutside0X128,
            uint256 feeGrowthOutside1X128,
            uint256 rewardGrowthOutsideX128,
            int56 tickCumulativeOutside,
            uint160 secondsPerLiquidityOutsideX128,
            uint32 secondsOutside,
            bool initialized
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TickLiquidityState {
    pub liquidity_gross: u128,
    pub liquidity_net: i128,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TickMapCompleteness {
    Complete {
        word_min: i16,
        word_max: i16,
        initialized_ticks: usize,
    },
    Incomplete {
        reason: String,
    },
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
        tick_spacing: i32,
        tick_completeness: TickMapCompleteness,
        ticks: BTreeMap<i32, TickLiquidityState>,
    },
    AerodromeCL {
        sqrt_price_x96: U256,
        tick: i32,
        liquidity: u128,
        tick_spacing: i32,
        tick_completeness: TickMapCompleteness,
        ticks: BTreeMap<i32, TickLiquidityState>,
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

    pub fn tick_completeness(&self) -> Option<&TickMapCompleteness> {
        match self {
            ProtocolPoolState::UniswapV3 {
                tick_completeness, ..
            }
            | ProtocolPoolState::AerodromeCL {
                tick_completeness, ..
            } => Some(tick_completeness),
            ProtocolPoolState::UniswapV2 { .. } | ProtocolPoolState::AerodromeV2 { .. } => None,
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
    IncompleteTickMap {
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
        let availability = match initial_state.tick_completeness() {
            Some(TickMapCompleteness::Incomplete { reason }) => {
                PoolAvailability::Unavailable(UnavailableReason::IncompleteTickMap {
                    detail: reason.clone(),
                })
            }
            _ => PoolAvailability::Available,
        };
        self.pools.insert(
            addr,
            PoolRecord {
                id,
                state: Some(initial_state),
                availability,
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
        let Some(state) = rec.state.as_ref() else {
            return Err(UnavailableReason::Uninitialized);
        };
        if let Some(TickMapCompleteness::Incomplete { reason }) = state.tick_completeness() {
            return Err(UnavailableReason::IncompleteTickMap {
                detail: reason.clone(),
            });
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
                    reconcile_required: exhausted
                        || self.head.is_none_or(|h| h.hash != parent_hash),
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
                    && self.head.is_some_and(|new_head| {
                        new_head.number + 1 == block_number && new_head.hash == parent_hash
                    });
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
                rec.availability =
                    PoolAvailability::Unavailable(UnavailableReason::ProtocolTransitionError {
                        detail: err.to_string(),
                    });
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
            ProtocolPoolState::UniswapV2 {
                reserve0, reserve1, ..
            },
            PoolEventKind::V2Sync {
                reserve0: r0,
                reserve1: r1,
            },
        ) => {
            *reserve0 = *r0;
            *reserve1 = *r1;
        }
        (
            ProtocolPoolState::AerodromeV2 {
                reserve0, reserve1, ..
            },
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
                tick_spacing,
                tick_completeness,
                ..
            }
            | ProtocolPoolState::AerodromeCL {
                sqrt_price_x96,
                tick,
                liquidity,
                tick_spacing,
                tick_completeness,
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
            if let TickMapCompleteness::Complete {
                word_min, word_max, ..
            } = tick_completeness
            {
                let word = (new_tick.div_euclid(*tick_spacing) >> 8) as i16;
                if word < *word_min || word > *word_max {
                    *tick_completeness = TickMapCompleteness::Incomplete {
                        reason: format!(
                            "Swap moved tick {new_tick} (word {word}) outside loaded tick window [{word_min}, {word_max}]"
                        ),
                    };
                }
            }
        }
        (
            ProtocolPoolState::UniswapV3 {
                tick,
                liquidity,
                tick_completeness,
                ticks,
                ..
            }
            | ProtocolPoolState::AerodromeCL {
                tick,
                liquidity,
                tick_completeness,
                ticks,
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
            if *amount > 0 {
                let amt_i128 = i128::try_from(*amount).context("Mint amount overflows i128")?;
                let lower_entry = ticks.entry(*tick_lower).or_default();
                lower_entry.liquidity_gross = lower_entry
                    .liquidity_gross
                    .checked_add(*amount)
                    .context("tickLower liquidityGross overflow")?;
                lower_entry.liquidity_net = lower_entry
                    .liquidity_net
                    .checked_add(amt_i128)
                    .context("tickLower liquidityNet overflow")?;

                let upper_entry = ticks.entry(*tick_upper).or_default();
                upper_entry.liquidity_gross = upper_entry
                    .liquidity_gross
                    .checked_add(*amount)
                    .context("tickUpper liquidityGross overflow")?;
                upper_entry.liquidity_net = upper_entry
                    .liquidity_net
                    .checked_sub(amt_i128)
                    .context("tickUpper liquidityNet underflow")?;

                if *tick >= *tick_lower && *tick < *tick_upper {
                    *liquidity = liquidity
                        .checked_add(*amount)
                        .context("Active CL liquidity overflow on Mint")?;
                }
                if let TickMapCompleteness::Complete {
                    initialized_ticks, ..
                } = tick_completeness
                {
                    *initialized_ticks = ticks.len();
                }
            }
        }
        (
            ProtocolPoolState::UniswapV3 {
                tick,
                liquidity,
                tick_completeness,
                ticks,
                ..
            }
            | ProtocolPoolState::AerodromeCL {
                tick,
                liquidity,
                tick_completeness,
                ticks,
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
            if *amount > 0 {
                let amt_i128 = i128::try_from(*amount).context("Burn amount overflows i128")?;
                {
                    let lower_entry = ticks.get_mut(tick_lower).with_context(|| {
                        format!("Burn missing initialized tickLower {tick_lower}")
                    })?;
                    lower_entry.liquidity_gross = lower_entry
                        .liquidity_gross
                        .checked_sub(*amount)
                        .context("tickLower liquidityGross underflow")?;
                    lower_entry.liquidity_net = lower_entry
                        .liquidity_net
                        .checked_sub(amt_i128)
                        .context("tickLower liquidityNet underflow")?;
                    if lower_entry.liquidity_gross == 0 {
                        ticks.remove(tick_lower);
                    }
                }
                {
                    let upper_entry = ticks.get_mut(tick_upper).with_context(|| {
                        format!("Burn missing initialized tickUpper {tick_upper}")
                    })?;
                    upper_entry.liquidity_gross = upper_entry
                        .liquidity_gross
                        .checked_sub(*amount)
                        .context("tickUpper liquidityGross underflow")?;
                    upper_entry.liquidity_net = upper_entry
                        .liquidity_net
                        .checked_add(amt_i128)
                        .context("tickUpper liquidityNet overflow")?;
                    if upper_entry.liquidity_gross == 0 {
                        ticks.remove(tick_upper);
                    }
                }
                if *tick >= *tick_lower && *tick < *tick_upper {
                    *liquidity = liquidity
                        .checked_sub(*amount)
                        .context("Active CL liquidity underflow on Burn")?;
                }
                if let TickMapCompleteness::Complete {
                    initialized_ticks, ..
                } = tick_completeness
                {
                    *initialized_ticks = ticks.len();
                }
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
                reserve0: u128::try_from(res.reserve0)
                    .context("AerodromeV2 reserve0 overflows u128")?,
                reserve1: u128::try_from(res.reserve1)
                    .context("AerodromeV2 reserve1 overflows u128")?,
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
            let tick_spacing = match id.tick_spacing {
                Some(ts) => ts,
                None => contract
                    .tickSpacing()
                    .block(block_id)
                    .call()
                    .await
                    .context("UniswapV3 tickSpacing call failed")?
                    ._0
                    .as_i32(),
            };
            let multicall3: Address = BASE_MULTICALL3_ADDRESS.parse().expect("valid multicall3");
            let (ticks, tick_completeness) = fetch_cl_initialized_ticks(
                provider,
                multicall3,
                id.address,
                PoolProtocol::UniswapV3,
                tick_spacing,
                block_id,
            )
            .await?;
            Ok(ProtocolPoolState::UniswapV3 {
                sqrt_price_x96: U256::from(slot0.sqrtPriceX96),
                tick: slot0.tick.as_i32(),
                liquidity: liq._0,
                tick_spacing,
                tick_completeness,
                ticks,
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
            let tick_spacing = match id.tick_spacing {
                Some(ts) => ts,
                None => contract
                    .tickSpacing()
                    .block(block_id)
                    .call()
                    .await
                    .context("AerodromeCL tickSpacing call failed")?
                    ._0
                    .as_i32(),
            };
            let multicall3: Address = BASE_MULTICALL3_ADDRESS.parse().expect("valid multicall3");
            let (ticks, tick_completeness) = fetch_cl_initialized_ticks(
                provider,
                multicall3,
                id.address,
                PoolProtocol::AerodromeCL,
                tick_spacing,
                block_id,
            )
            .await?;
            Ok(ProtocolPoolState::AerodromeCL {
                sqrt_price_x96: U256::from(slot0.sqrtPriceX96),
                tick: slot0.tick.as_i32(),
                liquidity: liq._0,
                tick_spacing,
                tick_completeness,
                ticks,
            })
        }
    }
}

pub fn cl_full_word_range(tick_spacing: i32) -> Result<(i16, i16)> {
    if tick_spacing <= 0 {
        bail!("tick_spacing must be positive, got {tick_spacing}");
    }
    let min_compressed = MIN_CL_TICK / tick_spacing;
    let max_compressed = MAX_CL_TICK / tick_spacing;
    let word_min = i16::try_from(min_compressed >> 8).context("word_min out of i16")?;
    let word_max = i16::try_from(max_compressed >> 8).context("word_max out of i16")?;
    Ok((word_min, word_max))
}

pub async fn fetch_cl_initialized_ticks<P, T>(
    provider: &P,
    multicall3_addr: Address,
    pool: Address,
    protocol: PoolProtocol,
    tick_spacing: i32,
    block_id: BlockId,
) -> Result<(BTreeMap<i32, TickLiquidityState>, TickMapCompleteness)>
where
    P: Provider<T>,
    T: Transport + Clone,
{
    let (word_min, word_max) = cl_full_word_range(tick_spacing)?;
    let mc = IMulticall3State::new(multicall3_addr, provider);

    let words: Vec<i16> = (word_min..=word_max).collect();
    let mut initialized_tick_indices: Vec<i32> = Vec::new();

    for chunk in words.chunks(MULTICALL_TICK_CHUNK_SIZE) {
        let calls: Vec<IMulticall3State::Call3> = chunk
            .iter()
            .map(|&w| {
                let call_data = match protocol {
                    PoolProtocol::UniswapV3 => {
                        IUniswapV3PoolState::tickBitmapCall { wordPosition: w }.abi_encode()
                    }
                    PoolProtocol::AerodromeCL => {
                        IAerodromeCLPoolState::tickBitmapCall { wordPosition: w }.abi_encode()
                    }
                    _ => unreachable!("non-CL protocol"),
                };
                IMulticall3State::Call3 {
                    target: pool,
                    allowFailure: false,
                    callData: call_data.into(),
                }
            })
            .collect();

        let res = mc
            .aggregate3(calls)
            .block(block_id)
            .call()
            .await
            .context("Multicall3 tickBitmap batch failed")?;
        if res.returnData.len() != chunk.len() {
            bail!(
                "Multicall3 tickBitmap length mismatch: expected {}, got {}",
                chunk.len(),
                res.returnData.len()
            );
        }
        for (&word, item) in chunk.iter().zip(res.returnData.iter()) {
            if !item.success {
                bail!("tickBitmap({word}) call failed on pool {pool:?}");
            }
            let word_bitmap = U256::abi_decode(&item.returnData, true)
                .with_context(|| format!("Failed to decode tickBitmap({word})"))?;
            if word_bitmap.is_zero() {
                continue;
            }
            for bit in 0..256_usize {
                if word_bitmap.bit(bit) {
                    let compressed = (word as i32) * 256 + (bit as i32);
                    let tick = compressed * tick_spacing;
                    if (MIN_CL_TICK..=MAX_CL_TICK).contains(&tick) {
                        initialized_tick_indices.push(tick);
                    }
                }
            }
        }
    }

    let mut ticks = BTreeMap::new();
    for chunk in initialized_tick_indices.chunks(MULTICALL_TICK_CHUNK_SIZE) {
        let calls: Vec<IMulticall3State::Call3> = chunk
            .iter()
            .map(|&t| {
                let tick_i24 = I24::try_from(t).expect("tick within int24 range");
                let call_data = match protocol {
                    PoolProtocol::UniswapV3 => {
                        IUniswapV3PoolState::ticksCall { tick: tick_i24 }.abi_encode()
                    }
                    PoolProtocol::AerodromeCL => {
                        IAerodromeCLPoolState::ticksCall { tick: tick_i24 }.abi_encode()
                    }
                    _ => unreachable!("non-CL protocol"),
                };
                IMulticall3State::Call3 {
                    target: pool,
                    allowFailure: false,
                    callData: call_data.into(),
                }
            })
            .collect();

        let res = mc
            .aggregate3(calls)
            .block(block_id)
            .call()
            .await
            .context("Multicall3 ticks() batch failed")?;
        if res.returnData.len() != chunk.len() {
            bail!(
                "Multicall3 ticks() length mismatch: expected {}, got {}",
                chunk.len(),
                res.returnData.len()
            );
        }
        for (&tick_idx, item) in chunk.iter().zip(res.returnData.iter()) {
            if !item.success {
                bail!("ticks({tick_idx}) call failed on pool {pool:?}");
            }
            let tick_state =
                validate_and_decode_cl_tick_return(protocol, tick_idx, &item.returnData)
                    .with_context(|| {
                        format!("Bitmap/tick storage inconsistency on pool {pool:?}")
                    })?;
            ticks.insert(tick_idx, tick_state);
        }
    }

    let completeness = TickMapCompleteness::Complete {
        word_min,
        word_max,
        initialized_ticks: ticks.len(),
    };
    Ok((ticks, completeness))
}

/// Validates and decodes a `ticks(tick_idx)` return payload for a bitmap-discovered tick.
/// Fails closed if `initialized == false` or `liquidityGross == 0`.
fn validate_and_decode_cl_tick_return(
    protocol: PoolProtocol,
    tick_idx: i32,
    return_data: &[u8],
) -> Result<TickLiquidityState> {
    let (liq_gross, liq_net, initialized) = match protocol {
        PoolProtocol::UniswapV3 => {
            let d = IUniswapV3PoolState::ticksCall::abi_decode_returns(return_data, true)
                .with_context(|| format!("Failed to decode V3 ticks({tick_idx})"))?;
            (d.liquidityGross, d.liquidityNet, d.initialized)
        }
        PoolProtocol::AerodromeCL => {
            let d = IAerodromeCLPoolState::ticksCall::abi_decode_returns(return_data, true)
                .with_context(|| format!("Failed to decode AeroCL ticks({tick_idx})"))?;
            (d.liquidityGross, d.liquidityNet, d.initialized)
        }
        _ => bail!("Non-CL protocol {protocol:?} does not support ticks()"),
    };
    if !initialized {
        bail!(
            "Bitmap-discovered tick {tick_idx} reported initialized=false (liquidityGross={liq_gross})"
        );
    }
    if liq_gross == 0 {
        bail!(
            "Bitmap-discovered tick {tick_idx} reported liquidityGross=0 (initialized={initialized})"
        );
    }
    Ok(TickLiquidityState {
        liquidity_gross: liq_gross,
        liquidity_net: liq_net,
    })
}

/// Computes expected active liquidity after moving from `start_tick` to `target_tick` across
/// initialized ticks in `ticks` (matching Uniswap V3 / Slipstream directional crossing semantics).
pub fn simulate_cl_liquidity_at_tick(
    start_tick: i32,
    target_tick: i32,
    start_liquidity: u128,
    ticks: &BTreeMap<i32, TickLiquidityState>,
) -> Result<u128> {
    let mut liq = i128::try_from(start_liquidity).context("start_liquidity overflows i128")?;
    if target_tick > start_tick {
        // Crossing upward (zeroForOne = false): cross initialized ticks t with start_tick < t <= target_tick
        for (&_t, st) in ticks.range((start_tick + 1)..=target_tick) {
            liq = liq
                .checked_add(st.liquidity_net)
                .context("Liquidity overflow crossing tick upward")?;
        }
    } else if target_tick < start_tick {
        // Crossing downward (zeroForOne = true): cross initialized ticks t with target_tick < t <= start_tick
        for (&_t, st) in ticks.range((target_tick + 1)..=start_tick).rev() {
            liq = liq
                .checked_sub(st.liquidity_net)
                .context("Liquidity underflow crossing tick downward")?;
        }
    }
    u128::try_from(liq).context("Resulting liquidity is negative")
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
                tick_completeness: lc,
                ticks: lticks,
                ..
            },
            ProtocolPoolState::UniswapV3 {
                sqrt_price_x96: rs,
                tick: rt,
                liquidity: rl,
                tick_completeness: rc,
                ticks: rticks,
                ..
            },
        )
        | (
            ProtocolPoolState::AerodromeCL {
                sqrt_price_x96: ls,
                tick: lt,
                liquidity: ll,
                tick_completeness: lc,
                ticks: lticks,
                ..
            },
            ProtocolPoolState::AerodromeCL {
                sqrt_price_x96: rs,
                tick: rt,
                liquidity: rl,
                tick_completeness: rc,
                ticks: rticks,
                ..
            },
        ) => {
            if !matches!(lc, TickMapCompleteness::Complete { .. }) {
                return Some(format!("Local CL tick map is incomplete: {lc:?}"));
            }
            if !matches!(rc, TickMapCompleteness::Complete { .. }) {
                return Some(format!("RPC CL tick map is incomplete: {rc:?}"));
            }
            if ls != rs || lt != rt || ll != rl {
                return Some(format!(
                    "CL state mismatch: local=(sqrt={ls}, tick={lt}, liq={ll}) vs rpc=(sqrt={rs}, tick={rt}, liq={rl})"
                ));
            }
            if lticks != rticks {
                let mut diffs = Vec::new();
                for (t, lv) in lticks {
                    match rticks.get(t) {
                        Some(rv) if rv == lv => {}
                        Some(rv) => diffs.push(format!("tick {t}: local={lv:?} vs rpc={rv:?}")),
                        None => diffs.push(format!("tick {t}: extra locally ({lv:?})")),
                    }
                    if diffs.len() >= 3 {
                        break;
                    }
                }
                if diffs.is_empty() {
                    for (t, rv) in rticks {
                        if !lticks.contains_key(t) {
                            diffs.push(format!("tick {t}: missing locally (rpc={rv:?})"));
                            if diffs.len() >= 3 {
                                break;
                            }
                        }
                    }
                }
                return Some(format!(
                    "CL initialized tick mismatch (local_count={}, rpc_count={}): {}",
                    lticks.len(),
                    rticks.len(),
                    diffs.join("; ")
                ));
            }
            None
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
                    tick_spacing: 10,
                    tick_completeness: TickMapCompleteness::Complete {
                        word_min: -346,
                        word_max: 346,
                        initialized_ticks: 0,
                    },
                    ticks: BTreeMap::new(),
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
                ticks,
                ..
            } => {
                assert_eq!(*sqrt_price_x96, U256::from(2000_u64));
                assert_eq!(*tick, 15);
                assert_eq!(*liquidity, 800);
                assert_eq!(
                    ticks.get(&0),
                    Some(&TickLiquidityState {
                        liquidity_gross: 100,
                        liquidity_net: 100,
                    })
                );
                assert_eq!(
                    ticks.get(&20),
                    Some(&TickLiquidityState {
                        liquidity_gross: 100,
                        liquidity_net: -100,
                    })
                );
                assert_eq!(
                    ticks.get(&50),
                    Some(&TickLiquidityState {
                        liquidity_gross: 200,
                        liquidity_net: 200,
                    })
                );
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
        let mut ticks = BTreeMap::new();
        ticks.insert(
            -100,
            TickLiquidityState {
                liquidity_gross: 500,
                liquidity_net: 500,
            },
        );
        ticks.insert(
            100,
            TickLiquidityState {
                liquidity_gross: 500,
                liquidity_net: -500,
            },
        );
        let completeness = TickMapCompleteness::Complete {
            word_min: -35,
            word_max: 34,
            initialized_ticks: 2,
        };
        let local = ProtocolPoolState::AerodromeCL {
            sqrt_price_x96: U256::from(123456_u64),
            tick: -42,
            liquidity: 9999,
            tick_spacing: 100,
            tick_completeness: completeness.clone(),
            ticks: ticks.clone(),
        };
        let rpc_same = ProtocolPoolState::AerodromeCL {
            sqrt_price_x96: U256::from(123456_u64),
            tick: -42,
            liquidity: 9999,
            tick_spacing: 100,
            tick_completeness: completeness.clone(),
            ticks: ticks.clone(),
        };
        let rpc_diff = ProtocolPoolState::AerodromeCL {
            sqrt_price_x96: U256::from(123457_u64),
            tick: -42,
            liquidity: 9999,
            tick_spacing: 100,
            tick_completeness: completeness.clone(),
            ticks: ticks.clone(),
        };
        let mut ticks_diff = ticks;
        ticks_diff.insert(
            200,
            TickLiquidityState {
                liquidity_gross: 100,
                liquidity_net: 100,
            },
        );
        let rpc_tick_diff = ProtocolPoolState::AerodromeCL {
            sqrt_price_x96: U256::from(123456_u64),
            tick: -42,
            liquidity: 9999,
            tick_spacing: 100,
            tick_completeness: TickMapCompleteness::Complete {
                word_min: -35,
                word_max: 34,
                initialized_ticks: 3,
            },
            ticks: ticks_diff,
        };
        let incomplete = ProtocolPoolState::AerodromeCL {
            sqrt_price_x96: U256::from(123456_u64),
            tick: -42,
            liquidity: 9999,
            tick_spacing: 100,
            tick_completeness: TickMapCompleteness::Incomplete {
                reason: "not loaded".to_string(),
            },
            ticks: BTreeMap::new(),
        };

        assert!(compare_pool_states(&local, &rpc_same).is_none());
        assert!(compare_pool_states(&local, &rpc_diff)
            .unwrap()
            .contains("CL state mismatch"));
        assert!(compare_pool_states(&local, &rpc_tick_diff)
            .unwrap()
            .contains("CL initialized tick mismatch"));
        assert!(compare_pool_states(&incomplete, &rpc_same)
            .unwrap()
            .contains("incomplete"));

        // Ensure I24/U160 types compile cleanly with sol! bindings
        let _ = (I24::ZERO, U160::ZERO);
    }

    #[test]
    fn test_incomplete_cl_tick_map_is_never_usable_for_quoting() {
        let mut store = PoolStateStore::new(8453);
        let v3 = v3_pool_id();
        let v3_addr = v3.address;
        store
            .initialize_pool(
                v3,
                ProtocolPoolState::UniswapV3 {
                    sqrt_price_x96: U256::from(1000_u64),
                    tick: 0,
                    liquidity: 500,
                    tick_spacing: 10,
                    tick_completeness: TickMapCompleteness::Incomplete {
                        reason: "baseline ticks not yet loaded".to_string(),
                    },
                    ticks: BTreeMap::new(),
                },
                100,
                hash(100),
            )
            .unwrap();

        assert!(matches!(
            store.usable_pool_state(&v3_addr, 100),
            Err(UnavailableReason::IncompleteTickMap { .. })
        ));
        assert!(store.usable_pools_at(100).is_empty());
    }

    #[test]
    fn test_tick_crossings_bidirectional_mint_burn_and_reorg_replay() {
        let mut store = PoolStateStore::new(8453);
        let v3 = v3_pool_id();
        let v3_addr = v3.address;

        // Baseline: active tick=10, position [0, 30) with L=1000, and [20, 50) with L=400.
        // At tick=10: only [0, 30) is in range -> active L=1000.
        // Crossing upward past tick=20 enters [20, 50) -> L becomes 1400.
        // Crossing upward past tick=30 exits [0, 30) -> L becomes 400.
        let mut initial_ticks = BTreeMap::new();
        initial_ticks.insert(
            0,
            TickLiquidityState {
                liquidity_gross: 1000,
                liquidity_net: 1000,
            },
        );
        initial_ticks.insert(
            20,
            TickLiquidityState {
                liquidity_gross: 400,
                liquidity_net: 400,
            },
        );
        initial_ticks.insert(
            30,
            TickLiquidityState {
                liquidity_gross: 1000,
                liquidity_net: -1000,
            },
        );
        initial_ticks.insert(
            50,
            TickLiquidityState {
                liquidity_gross: 400,
                liquidity_net: -400,
            },
        );

        store
            .initialize_pool(
                v3,
                ProtocolPoolState::UniswapV3 {
                    sqrt_price_x96: U256::from(1000_u64),
                    tick: 10,
                    liquidity: 1000,
                    tick_spacing: 10,
                    tick_completeness: TickMapCompleteness::Complete {
                        word_min: -346,
                        word_max: 346,
                        initialized_ticks: 4,
                    },
                    ticks: initial_ticks.clone(),
                },
                100,
                hash(100),
            )
            .unwrap();

        // Verify bidirectional tick crossing math from tick=10 (L=1000) -> tick=35 -> tick=25 -> tick=5
        assert_eq!(
            simulate_cl_liquidity_at_tick(10, 25, 1000, &initial_ticks).unwrap(),
            1400
        );
        assert_eq!(
            simulate_cl_liquidity_at_tick(10, 35, 1000, &initial_ticks).unwrap(),
            400
        );
        assert_eq!(
            simulate_cl_liquidity_at_tick(35, 25, 400, &initial_ticks).unwrap(),
            1400
        );
        assert_eq!(
            simulate_cl_liquidity_at_tick(25, 5, 1400, &initial_ticks).unwrap(),
            1000
        );

        // Block 101 (Fork A):
        // tx=0, log=0: Mint [40, 60) amount 300 (above current tick 10)
        // tx=0, log=1: Swap crosses upward from tick 10 -> tick 35 (L becomes 400)
        // tx=1, log=0: Burn [20, 50) amount 400 (fully removes tick 20 and tick 50; 35 is in [20,50) so active L becomes 0)
        // tx=1, log=1: Swap crosses downward from tick 35 -> tick 25 (crosses 30 downward -> L becomes 1000)
        let block_101_events = vec![
            PoolLogEvent {
                key: PoolEventKey {
                    block_number: 101,
                    tx_index: 0,
                    log_index: 0,
                },
                block_hash: hash(101),
                pool_address: v3_addr,
                kind: PoolEventKind::ClMint {
                    tick_lower: 40,
                    tick_upper: 60,
                    amount: 300,
                },
            },
            PoolLogEvent {
                key: PoolEventKey {
                    block_number: 101,
                    tx_index: 0,
                    log_index: 1,
                },
                block_hash: hash(101),
                pool_address: v3_addr,
                kind: PoolEventKind::ClSwap {
                    amount0: I256::ZERO,
                    amount1: I256::ZERO,
                    sqrt_price_x96: U256::from(2000_u64),
                    liquidity: 400,
                    tick: 35,
                },
            },
            PoolLogEvent {
                key: PoolEventKey {
                    block_number: 101,
                    tx_index: 1,
                    log_index: 0,
                },
                block_hash: hash(101),
                pool_address: v3_addr,
                kind: PoolEventKind::ClBurn {
                    tick_lower: 20,
                    tick_upper: 50,
                    amount: 400,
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
                kind: PoolEventKind::ClSwap {
                    amount0: I256::ZERO,
                    amount1: I256::ZERO,
                    sqrt_price_x96: U256::from(1500_u64),
                    liquidity: 1000,
                    tick: 25,
                },
            },
        ];

        store
            .apply_block_logs(101, hash(101), hash(100), block_101_events)
            .unwrap();

        let rec_101 = store.usable_pool_state(&v3_addr, 101).unwrap();
        match rec_101.state.as_ref().unwrap() {
            ProtocolPoolState::UniswapV3 {
                tick,
                liquidity,
                ticks,
                ..
            } => {
                assert_eq!(*tick, 25);
                assert_eq!(*liquidity, 1000);
                // Ticks 20 and 50 were fully burned and must be cleared
                assert!(!ticks.contains_key(&20));
                assert!(!ticks.contains_key(&50));
                assert!(ticks.contains_key(&40));
                assert!(ticks.contains_key(&60));
                // Crossing from 25 -> 45 now crosses 30 (-1000) and 40 (+300) -> 300
                assert_eq!(
                    simulate_cl_liquidity_at_tick(25, 45, *liquidity, ticks).unwrap(),
                    300
                );
            }
            other => panic!("unexpected state: {other:?}"),
        }

        // Reorg block 101 -> Fork B (hash 201, parent hash 100)
        let reorg = store
            .apply_block_logs(101, hash(201), hash(100), vec![])
            .unwrap();
        assert_eq!(
            reorg,
            BlockApplyOutcome::ReorgRolledBack {
                fork_block: 101,
                rolled_back_blocks: vec![101],
                reconcile_required: false,
            }
        );
        // Must have rolled back to exact baseline tick map at block 100!
        let rec_100 = store.usable_pool_state(&v3_addr, 100).unwrap();
        match rec_100.state.as_ref().unwrap() {
            ProtocolPoolState::UniswapV3 {
                tick,
                liquidity,
                ticks,
                ..
            } => {
                assert_eq!(*tick, 10);
                assert_eq!(*liquidity, 1000);
                assert_eq!(ticks, &initial_ticks);
            }
            other => panic!("unexpected state: {other:?}"),
        }

        // Replay Fork B block 101 with a single downward swap to tick 5 (no crossing)
        store
            .apply_block_logs(
                101,
                hash(201),
                hash(100),
                vec![PoolLogEvent {
                    key: PoolEventKey {
                        block_number: 101,
                        tx_index: 0,
                        log_index: 0,
                    },
                    block_hash: hash(201),
                    pool_address: v3_addr,
                    kind: PoolEventKind::ClSwap {
                        amount0: I256::ZERO,
                        amount1: I256::ZERO,
                        sqrt_price_x96: U256::from(900_u64),
                        liquidity: 1000,
                        tick: 5,
                    },
                }],
            )
            .unwrap();
        let rec_fork_b = store.usable_pool_state(&v3_addr, 101).unwrap();
        match rec_fork_b.state.as_ref().unwrap() {
            ProtocolPoolState::UniswapV3 {
                tick,
                liquidity,
                ticks,
                ..
            } => {
                assert_eq!(*tick, 5);
                assert_eq!(*liquidity, 1000);
                assert_eq!(ticks, &initial_ticks);
            }
            other => panic!("unexpected state: {other:?}"),
        }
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
            store
                .apply_block_logs(b, hash(b as u8), hash((b - 1) as u8), vec![])
                .unwrap();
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
            Err(UnavailableReason::ReorgHistoryExhausted {
                fork_block: 101,
                ..
            })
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

    #[test]
    fn test_bitmap_discovered_tick_contradicting_storage_fails_closed() {
        // Uniswap V3: initialized == false must fail even if liquidityGross > 0
        let v3_uninit = IUniswapV3PoolState::ticksCall::abi_encode_returns(&(
            500_u128,
            500_i128,
            U256::ZERO,
            U256::ZERO,
            alloy::primitives::aliases::I56::ZERO,
            U160::ZERO,
            0_u32,
            false,
        ));
        let err = validate_and_decode_cl_tick_return(PoolProtocol::UniswapV3, 100, &v3_uninit)
            .unwrap_err();
        assert!(err.to_string().contains("initialized=false"));

        // Uniswap V3: liquidityGross == 0 must fail even if initialized == true
        let v3_zero_gross = IUniswapV3PoolState::ticksCall::abi_encode_returns(&(
            0_u128,
            0_i128,
            U256::ZERO,
            U256::ZERO,
            alloy::primitives::aliases::I56::ZERO,
            U160::ZERO,
            0_u32,
            true,
        ));
        let err = validate_and_decode_cl_tick_return(PoolProtocol::UniswapV3, 100, &v3_zero_gross)
            .unwrap_err();
        assert!(err.to_string().contains("liquidityGross=0"));

        // Aerodrome CL: initialized == false must fail
        let aero_uninit = IAerodromeCLPoolState::ticksCall::abi_encode_returns(&(
            250_u128,
            -250_i128,
            0_i128,
            U256::ZERO,
            U256::ZERO,
            U256::ZERO,
            alloy::primitives::aliases::I56::ZERO,
            U160::ZERO,
            0_u32,
            false,
        ));
        let err = validate_and_decode_cl_tick_return(PoolProtocol::AerodromeCL, -200, &aero_uninit)
            .unwrap_err();
        assert!(err.to_string().contains("initialized=false"));

        // Valid initialized tick with liquidityGross > 0 succeeds
        let v3_ok = IUniswapV3PoolState::ticksCall::abi_encode_returns(&(
            500_u128,
            500_i128,
            U256::ZERO,
            U256::ZERO,
            alloy::primitives::aliases::I56::ZERO,
            U160::ZERO,
            0_u32,
            true,
        ));
        assert_eq!(
            validate_and_decode_cl_tick_return(PoolProtocol::UniswapV3, 100, &v3_ok).unwrap(),
            TickLiquidityState {
                liquidity_gross: 500,
                liquidity_net: 500,
            }
        );
    }
}
