use alloy::eips::BlockId;
use alloy::primitives::{
    aliases::{I24, U24},
    Address, Bytes, U160, U256,
};
use alloy::providers::{Provider, ProviderBuilder, WsConnect};
use alloy::sol;
use alloy::sol_types::SolCall;
use alloy::transports::Transport;
use anyhow::{Context, Result};
use futures::future::join_all;
use shared::completeness::{
    classify_data_failure, CheckpointPersistenceHandle, CheckpointPersistenceWorker,
    DataCompletenessStore, DataFailureKind, OPEN_ENDED_RANGE_END,
};
use shared::config::{redact_url_credentials, SystemConfig};
use shared::tax::POST_TAX_RETENTION;
use shared::types::{
    ArbitrageSignal, DexKind, PipelineTelemetryEvent, ScanMode, SwapLegSpec, TelemetryCounters,
    WatchedPair,
};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch, Mutex, Notify, Semaphore, SemaphorePermit};
use tokio::time::{sleep, sleep_until};
use tracing::{error, info, warn};

const MULTICALL_CHUNK_SIZE: usize = 80;
const RECOVERY_QUEUE_CAPACITY: usize = 256;
const MAX_SCANNED_RETAIN: usize = 10_000;

sol! {
    #[sol(rpc)]
    interface IMulticall3 {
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
        function getBlockNumber() external view returns (uint256 blockNumber);
    }

    interface IUniswapV2Router {
        function getAmountsOut(uint256 amountIn, address[] calldata path) external view returns (uint256[] memory amounts);
    }

    interface IQuoterV2 {
        struct QuoteExactInputSingleParams {
            address tokenIn;
            address tokenOut;
            uint256 amountIn;
            uint24 fee;
            uint160 sqrtPriceLimitX96;
        }
        function quoteExactInputSingle(QuoteExactInputSingleParams memory params)
            external
            returns (uint256 amountOut, uint160 sqrtPriceX96After, uint32 initializedTicksCrossed, uint256 gasEstimate);
    }

    interface IAeroRouter {
        struct Route {
            address from;
            address to;
            bool stable;
            address factory;
        }
        function getAmountsOut(uint256 amountIn, Route[] memory routes) external view returns (uint256[] memory amounts);
    }

    interface IAeroClQuoter {
        struct QuoteExactInputSingleParams {
            address tokenIn;
            address tokenOut;
            uint256 amountIn;
            int24 tickSpacing;
            uint160 sqrtPriceLimitX96;
        }
        function quoteExactInputSingle(QuoteExactInputSingleParams memory params)
            external
            returns (uint256 amountOut, uint160 sqrtPriceX96After, uint32 initializedTicksCrossed, uint256 gasEstimate);
    }
}

#[derive(Clone, Copy)]
enum LegQuoter {
    V2 {
        router: Address,
    },
    V3 {
        quoter: Address,
        router: Address,
        fee: u32,
    },
    AeroV2 {
        router: Address,
        factory: Address,
        stable: bool,
    },
    AeroCl {
        quoter: Address,
        router: Address,
        tick_spacing: i32,
    },
}

impl LegQuoter {
    fn to_spec(&self) -> SwapLegSpec {
        match *self {
            LegQuoter::V2 { router } => SwapLegSpec {
                kind: DexKind::UniswapV2,
                router,
                factory: Address::ZERO,
                fee_or_tick_spacing: 0,
                stable: false,
            },
            LegQuoter::V3 { router, fee, .. } => SwapLegSpec {
                kind: DexKind::UniswapV3,
                router,
                factory: Address::ZERO,
                fee_or_tick_spacing: fee as i32,
                stable: false,
            },
            LegQuoter::AeroV2 {
                router,
                factory,
                stable,
            } => SwapLegSpec {
                kind: DexKind::AerodromeV2,
                router,
                factory,
                fee_or_tick_spacing: 0,
                stable,
            },
            LegQuoter::AeroCl {
                router,
                tick_spacing,
                ..
            } => SwapLegSpec {
                kind: DexKind::AerodromeCL,
                router,
                factory: Address::ZERO,
                fee_or_tick_spacing: tick_spacing,
                stable: false,
            },
        }
    }

    fn encode_quote(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> (Address, Bytes) {
        match *self {
            LegQuoter::V2 { router } => {
                let data = IUniswapV2Router::getAmountsOutCall {
                    amountIn: amount_in,
                    path: vec![token_in, token_out],
                }
                .abi_encode();
                (router, Bytes::from(data))
            }
            LegQuoter::V3 { quoter, fee, .. } => {
                let data = IQuoterV2::quoteExactInputSingleCall {
                    params: IQuoterV2::QuoteExactInputSingleParams {
                        tokenIn: token_in,
                        tokenOut: token_out,
                        amountIn: amount_in,
                        fee: U24::from(fee),
                        sqrtPriceLimitX96: U160::ZERO,
                    },
                }
                .abi_encode();
                (quoter, Bytes::from(data))
            }
            LegQuoter::AeroV2 {
                router,
                factory,
                stable,
            } => {
                let data = IAeroRouter::getAmountsOutCall {
                    amountIn: amount_in,
                    routes: vec![IAeroRouter::Route {
                        from: token_in,
                        to: token_out,
                        stable,
                        factory,
                    }],
                }
                .abi_encode();
                (router, Bytes::from(data))
            }
            LegQuoter::AeroCl {
                quoter,
                tick_spacing,
                ..
            } => {
                let ts = I24::try_from(tick_spacing).unwrap_or_default();
                let data = IAeroClQuoter::quoteExactInputSingleCall {
                    params: IAeroClQuoter::QuoteExactInputSingleParams {
                        tokenIn: token_in,
                        tokenOut: token_out,
                        amountIn: amount_in,
                        tickSpacing: ts,
                        sqrtPriceLimitX96: U160::ZERO,
                    },
                }
                .abi_encode();
                (quoter, Bytes::from(data))
            }
        }
    }

    fn decode_amount_out(&self, data: &[u8]) -> Option<U256> {
        match *self {
            LegQuoter::V2 { .. } => {
                IUniswapV2Router::getAmountsOutCall::abi_decode_returns(data, false)
                    .ok()
                    .and_then(|r| r.amounts.get(1).copied())
            }
            LegQuoter::V3 { .. } => {
                IQuoterV2::quoteExactInputSingleCall::abi_decode_returns(data, false)
                    .ok()
                    .map(|r| r.amountOut)
            }
            LegQuoter::AeroV2 { .. } => {
                IAeroRouter::getAmountsOutCall::abi_decode_returns(data, false)
                    .ok()
                    .and_then(|r| r.amounts.get(1).copied())
            }
            LegQuoter::AeroCl { .. } => {
                IAeroClQuoter::quoteExactInputSingleCall::abi_decode_returns(data, false)
                    .ok()
                    .map(|r| r.amountOut)
            }
        }
    }
}

struct CandidateRoute {
    pair: WatchedPair,
    leg1: LegQuoter,
    leg2: LegQuoter,
    label: String,
    dir_label: &'static str,
    loan_wei: u128,
}

const BLOCK_HEADER_QUEUE_CAPACITY: usize = 64;
const MAX_RECOVERY_BLOCKS_PER_GAP: u64 = 3;
const MAX_RECOVERY_RETRIES: u32 = 2;
const RECOVERY_RETRY_DELAY_MS: u64 = 100;
// Conservative lower-bound gas units for pre-filtering only (not an actual cost model).
const PREFILTER_MIN_GAS_UNITS_FLOOR: u128 = 100_000;
const PREFILTER_MIN_GAS_PRICE_WEI_FLOOR: u128 = 1_000_000; // 0.001 gwei

#[derive(Debug, Clone)]
pub struct BlockHeaderEvent {
    pub block_number: u64,
    pub provider_timestamp_secs: Option<u64>,
    pub ws_received_at: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockDeliveryAction {
    ProcessRealtime,
    IgnoreDuplicate,
    ProcessOutOfOrder,
    RecoverAndProcess {
        missed_blocks: Vec<u64>,
        unrecovered_count: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryFailureRecord {
    pub block_number: u64,
    pub attempts: u32,
    pub error: String,
}

#[derive(Debug, Default)]
pub struct BlockDeliveryTracker {
    pub last_seen_block: Option<u64>,
    pub gaps: u64,
    pub missing_blocks_total: u64,
    pub unrecovered_blocks_total: u64,
    pub duplicates: u64,
    pub out_of_order: u64,
    pub realtime_scans: u64,
    pub recovery_attempts: u64,
    pub recovery_successes: u64,
    pub recovery_failures: u64,
    pub failed_recovery_blocks: Vec<RecoveryFailureRecord>,
}

impl BlockDeliveryTracker {
    pub fn record_recovery_attempt(&mut self) {
        self.recovery_attempts += 1;
    }

    pub fn record_recovery_success(&mut self) {
        self.recovery_successes += 1;
    }

    pub fn record_recovery_exhausted(&mut self, block_number: u64, attempts: u32, error: String) {
        self.recovery_failures += 1;
        self.unrecovered_blocks_total += 1;
        if self.failed_recovery_blocks.len() >= 100 {
            self.failed_recovery_blocks.remove(0);
        }
        self.failed_recovery_blocks.push(RecoveryFailureRecord {
            block_number,
            attempts,
            error,
        });
    }

    pub fn on_header(&mut self, block_number: u64) -> BlockDeliveryAction {
        match self.last_seen_block {
            None => {
                self.last_seen_block = Some(block_number);
                self.realtime_scans += 1;
                BlockDeliveryAction::ProcessRealtime
            }
            Some(prev) if block_number == prev => {
                self.duplicates += 1;
                BlockDeliveryAction::IgnoreDuplicate
            }
            Some(prev) if block_number < prev => {
                self.out_of_order += 1;
                BlockDeliveryAction::ProcessOutOfOrder
            }
            Some(prev) if block_number == prev + 1 => {
                self.last_seen_block = Some(block_number);
                self.realtime_scans += 1;
                BlockDeliveryAction::ProcessRealtime
            }
            Some(prev) => {
                let gap = block_number - prev - 1;
                self.gaps += 1;
                self.missing_blocks_total += gap;
                let recover_start = if gap > MAX_RECOVERY_BLOCKS_PER_GAP {
                    let unrec = gap - MAX_RECOVERY_BLOCKS_PER_GAP;
                    self.unrecovered_blocks_total += unrec;
                    block_number - MAX_RECOVERY_BLOCKS_PER_GAP
                } else {
                    prev + 1
                };
                let missed_blocks: Vec<u64> = (recover_start..block_number).collect();
                let unrecovered_count = gap.saturating_sub(missed_blocks.len() as u64);
                self.last_seen_block = Some(block_number);
                self.realtime_scans += 1;
                BlockDeliveryAction::RecoverAndProcess {
                    missed_blocks,
                    unrecovered_count,
                }
            }
        }
    }
}

async fn recover_missed_blocks_with<F, Fut>(
    tracker: &mut BlockDeliveryTracker,
    missed_blocks: &[u64],
    telemetry: Option<&TelemetrySink>,
    mut scan_fn: F,
) -> Vec<(u64, bool)>
where
    F: FnMut(u64, BlockId) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let mut outcomes = Vec::with_capacity(missed_blocks.len());
    for &missed in missed_blocks {
        let exact_block_id = BlockId::number(missed);
        let mut attempt = 0_u32;
        let mut last_err: Option<String> = None;
        let mut succeeded = false;
        while attempt <= MAX_RECOVERY_RETRIES {
            attempt += 1;
            tracker.record_recovery_attempt();
            match scan_fn(missed, exact_block_id).await {
                Ok(()) => {
                    tracker.record_recovery_success();
                    succeeded = true;
                    break;
                }
                Err(e) => {
                    let raw = format!("{e:#}");
                    let redacted = redact_url_credentials(&raw);
                    let kind = classify_data_failure(&redacted);
                    let summary = truncate_error_summary(&redacted, 240);
                    emit_telemetry(
                        telemetry,
                        PipelineTelemetryEvent::RecoveryRetryAttemptFailed {
                            block_number: missed,
                            attempt,
                            failure_kind: kind,
                            error_summary: summary,
                        },
                    );
                    last_err = Some(raw);
                    if attempt <= MAX_RECOVERY_RETRIES {
                        sleep(Duration::from_millis(
                            RECOVERY_RETRY_DELAY_MS * attempt as u64,
                        ))
                        .await;
                    }
                }
            }
        }
        if succeeded {
            emit_telemetry(
                telemetry,
                PipelineTelemetryEvent::RecoveryOutcome {
                    block_number: missed,
                    succeeded: true,
                    failure_kind: None,
                    error_summary: None,
                },
            );
        } else {
            let err_msg = last_err.unwrap_or_else(|| "unknown recovery error".to_string());
            let redacted = redact_url_credentials(&err_msg);
            let failure_kind = classify_data_failure(&redacted);
            let summary = truncate_error_summary(&redacted, 240);
            tracker.record_recovery_exhausted(missed, attempt, redacted.clone());
            warn!(
                block = missed,
                attempts = attempt,
                failure_kind = failure_kind.as_str(),
                error = %summary,
                "Historical block recovery exhausted retries"
            );
            emit_telemetry(
                telemetry,
                PipelineTelemetryEvent::BlockDeliveryIssue {
                    kind: "RECOVERY_FAILED",
                    block_number: missed,
                    expected_block: missed,
                    first_missing_block: missed,
                    missing_count: 1,
                    unrecovered_count: 1,
                },
            );
            emit_telemetry(
                telemetry,
                PipelineTelemetryEvent::RecoveryOutcome {
                    block_number: missed,
                    succeeded: false,
                    failure_kind: Some(failure_kind),
                    error_summary: Some(summary),
                },
            );
        }
        outcomes.push((missed, succeeded));
    }
    outcomes
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefilterDecision {
    pub passed: bool,
    pub reason: &'static str,
    pub gross_wei: u128,
    pub min_cost_floor_wei: u128,
}

/// Deliberately permissive lower-bound pre-filter executed before RPC-heavy simulation.
/// Uses `shared::tax::POST_TAX_RETENTION` and never rejects if optional `eth_inr_rate` is unavailable.
/// This is NOT a full transaction-cost model; the simulator performs full L2/L1/flash/tax evaluation.
pub fn evaluate_cheap_prefilter(
    loan_wei: u128,
    expected_final_wei: u128,
    min_net_profit_inr: f64,
    eth_inr_rate: Option<f64>,
    min_gas_units_floor: u128,
    min_gas_price_wei_floor: u128,
) -> PrefilterDecision {
    if expected_final_wei <= loan_wei {
        return PrefilterDecision {
            passed: false,
            reason: "ZERO_OR_NEGATIVE_GROSS",
            gross_wei: 0,
            min_cost_floor_wei: 0,
        };
    }
    let gross_wei = expected_final_wei - loan_wei;
    let l2_floor_wei = min_gas_units_floor.saturating_mul(min_gas_price_wei_floor);
    let min_net_floor_wei = match eth_inr_rate {
        Some(rate) if rate > 0.0 && min_net_profit_inr > 0.0 => {
            let min_gross_eth = (min_net_profit_inr / POST_TAX_RETENTION) / rate;
            (min_gross_eth * 1e18_f64).round() as u128
        }
        _ => 0,
    };
    let min_cost_floor_wei = l2_floor_wei.saturating_add(min_net_floor_wei);
    if gross_wei >= min_cost_floor_wei {
        PrefilterDecision {
            passed: true,
            reason: "PASSED",
            gross_wei,
            min_cost_floor_wei,
        }
    } else {
        PrefilterDecision {
            passed: false,
            reason: "BELOW_LOWER_BOUND_FLOOR",
            gross_wei,
            min_cost_floor_wei,
        }
    }
}

pub type TelemetrySink = (mpsc::Sender<PipelineTelemetryEvent>, Arc<TelemetryCounters>);

fn emit_telemetry(sink: Option<&TelemetrySink>, ev: PipelineTelemetryEvent) {
    if let Some((tx, counters)) = sink {
        counters.record_attempt();
        match tx.try_send(ev) {
            Ok(()) => counters.record_delivered(),
            Err(_) => counters.record_dropped(),
        }
    }
}

fn truncate_error_summary(raw: &str, max_chars: usize) -> String {
    if raw.chars().count() <= max_chars {
        raw.to_string()
    } else {
        raw.chars().take(max_chars).collect()
    }
}

async fn await_checkpoint_ack<F>(
    ack: &std::sync::atomic::AtomicU8,
    is_worker_exited: F,
    block_number: u64,
) -> Result<()>
where
    F: Fn() -> bool,
{
    loop {
        match ack.load(Ordering::Acquire) {
            1 => return Ok(()),
            2 => anyhow::bail!("Checkpoint SQLite write failed for block {block_number}"),
            _ => {
                if is_worker_exited() {
                    match ack.load(Ordering::Acquire) {
                        1 => return Ok(()),
                        2 => anyhow::bail!("Checkpoint SQLite write failed for block {block_number}"),
                        _ => anyhow::bail!(
                            "CheckpointPersistenceWorker terminated unexpectedly before acknowledging block {block_number}"
                        ),
                    }
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
    }
}

/// Cooperative, non-blocking lossless checkpoint enqueue with durable SQLite write confirmation.
/// Uses `try_enqueue_block_completed_with_ack` and yields via `tokio::time::sleep` until the
/// background worker confirms SQLite commit (`ack == 1`), or returns `Err` on write failure (`ack == 2`).
pub async fn enqueue_checkpoint_lossless_confirmed(
    cp: &CheckpointPersistenceHandle,
    chain_id: u64,
    dataset_kind: &str,
    range_start: u64,
    range_end: u64,
    block_number: u64,
) -> Result<()> {
    let ack = loop {
        if let Some(a) = cp.try_enqueue_block_completed_with_ack(
            chain_id,
            dataset_kind,
            range_start,
            range_end,
            block_number,
        )? {
            break a;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    };
    await_checkpoint_ack(&ack, || cp.is_worker_exited(), block_number).await
}

/// Cooperative, non-blocking lossless checkpoint enqueue for async Tokio tasks.
/// Uses `try_enqueue_block_completed` and yields via `tokio::time::sleep` if the bounded
/// queue is saturated, never blocking a Tokio runtime worker thread and never silently dropping.
pub async fn enqueue_checkpoint_lossless(
    cp: &CheckpointPersistenceHandle,
    chain_id: u64,
    dataset_kind: &str,
    range_start: u64,
    range_end: u64,
    block_number: u64,
) -> Result<()> {
    loop {
        if cp.try_enqueue_block_completed(
            chain_id,
            dataset_kind,
            range_start,
            range_end,
            block_number,
        )? {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// Resumable bounded-range acquisition runner backed by `DataCompletenessStore::next_resume_block`
/// and `CheckpointPersistenceWorker`. Fails closed if checkpoint state cannot be read, persists
/// completed blocks during acquisition, and never advances the contiguous cursor past a failed block.
pub async fn run_resumable_acquisition_range<F, Fut>(
    db_path: &str,
    checkpoint_handle: &CheckpointPersistenceHandle,
    chain_id: u64,
    dataset_kind: &str,
    range_start: u64,
    range_end: u64,
    shutdown_rx: &mut watch::Receiver<bool>,
    telemetry: Option<&TelemetrySink>,
    mut scan_fn: F,
) -> Result<u64>
where
    F: FnMut(u64) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let resume_opt = {
        let store = DataCompletenessStore::new(db_path)?;
        store.next_resume_block(chain_id, dataset_kind, range_start, range_end)?
    };
    let Some(resume_from) = resume_opt else {
        info!(
            chain_id,
            dataset_kind,
            range_start,
            range_end,
            "Acquisition range already COMPLETE in checkpoint store; skipping"
        );
        return Ok(0);
    };

    info!(
        chain_id,
        dataset_kind,
        range_start,
        range_end,
        resume_from,
        "Resuming bounded acquisition range from durable contiguous checkpoint"
    );

    let mut completed = 0_u64;
    for blk in resume_from..=range_end {
        if *shutdown_rx.borrow() {
            warn!(
                block = blk,
                "Shutdown requested during resumable acquisition range"
            );
            break;
        }
        match scan_fn(blk).await {
            Ok(()) => {
                enqueue_checkpoint_lossless(
                    checkpoint_handle,
                    chain_id,
                    dataset_kind,
                    range_start,
                    range_end,
                    blk,
                )
                .await?;
                completed += 1;
            }
            Err(e) => {
                let redacted = redact_url_credentials(&format!("{e:#}"));
                let failure_kind = classify_data_failure(&redacted);
                let summary = truncate_error_summary(&redacted, 240);
                error!(
                    block = blk,
                    failure_kind = failure_kind.as_str(),
                    error = %summary,
                    "Resumable acquisition block scan failed"
                );
                emit_telemetry(
                    telemetry,
                    PipelineTelemetryEvent::BlockScanFailed {
                        block_number: blk,
                        is_recovery: false,
                        failure_kind,
                        error_summary: Some(summary),
                    },
                );
            }
        }
    }
    Ok(completed)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveBackfillResult {
    pub stream_start: u64,
    pub reconciled_head: u64,
    pub succeeded_blocks: Vec<u64>,
    pub failed_blocks: Vec<u64>,
}

/// Initializes or resumes the live-stream checkpoint (`range_end = OPEN_ENDED_RANGE_END`),
/// establishes an initial baseline if none exists (never claiming coverage before that baseline),
/// and backfills any blocks missed between the durable cursor and `current_head`.
/// Failed backfill blocks are retained in `failed_blocks` and never checkpointed.
#[allow(clippy::too_many_arguments)]
pub async fn prepare_and_backfill_live_stream<F, Fut>(
    db_path: &str,
    checkpoint_handle: &CheckpointPersistenceHandle,
    chain_id: u64,
    dataset_kind: &str,
    current_head: u64,
    shutdown_rx: &mut watch::Receiver<bool>,
    telemetry: Option<&TelemetrySink>,
    mut scan_fn: F,
) -> Result<LiveBackfillResult>
where
    F: FnMut(u64) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let (stream_start, resume_from) = {
        let store = DataCompletenessStore::new(db_path)?;
        match store.latest_live_stream_checkpoint(chain_id, dataset_kind)? {
            Some((rs, _, last_opt)) => {
                let next = last_opt.map(|b| b.saturating_add(1)).unwrap_or(rs);
                (rs, next)
            }
            None => {
                let (rs, _) =
                    store.initialize_live_baseline(chain_id, dataset_kind, current_head)?;
                (rs, current_head)
            }
        }
    };

    if current_head < resume_from {
        return Ok(LiveBackfillResult {
            stream_start,
            reconciled_head: current_head.max(stream_start),
            succeeded_blocks: Vec::new(),
            failed_blocks: Vec::new(),
        });
    }

    info!(
        chain_id,
        dataset_kind,
        stream_start,
        resume_from,
        current_head,
        "Backfilling live stream from durable contiguous checkpoint to chain head"
    );

    let mut succeeded_blocks = Vec::new();
    let mut failed_blocks = Vec::new();
    for blk in resume_from..=current_head {
        if *shutdown_rx.borrow() {
            warn!(
                block = blk,
                "Shutdown requested during live-stream backfill"
            );
            break;
        }
        match scan_fn(blk).await {
            Ok(()) => {
                enqueue_checkpoint_lossless(
                    checkpoint_handle,
                    chain_id,
                    dataset_kind,
                    stream_start,
                    OPEN_ENDED_RANGE_END,
                    blk,
                )
                .await?;
                succeeded_blocks.push(blk);
            }
            Err(e) => {
                let redacted = redact_url_credentials(&format!("{e:#}"));
                let failure_kind = classify_data_failure(&redacted);
                let summary = truncate_error_summary(&redacted, 240);
                error!(
                    block = blk,
                    failure_kind = failure_kind.as_str(),
                    error = %summary,
                    "Live-stream backfill block scan failed"
                );
                failed_blocks.push(blk);
                emit_telemetry(
                    telemetry,
                    PipelineTelemetryEvent::BlockScanFailed {
                        block_number: blk,
                        is_recovery: false,
                        failure_kind,
                        error_summary: Some(summary),
                    },
                );
            }
        }
    }

    Ok(LiveBackfillResult {
        stream_start,
        reconciled_head: current_head,
        succeeded_blocks,
        failed_blocks,
    })
}

/// Reconciles startup backfill results with WebSocket headers buffered while backfill ran:
/// - Marks `succeeded_blocks` in `rec_coord` to deduplicate later WS/recovery work.
/// - Enqueues `failed_blocks` through `rec_coord` for bounded retry and direct checkpointing.
/// - Seeds `delivery.last_seen_block` to `backfill.reconciled_head` (only after all blocks
///   <= `reconciled_head` are either scanned or queued in `rec_coord`).
/// - Deduplicates buffered WS headers `<= reconciled_head` and returns the latest header
///   `> reconciled_head` (enqueuing any intermediate gap blocks into `rec_coord`).
async fn reconcile_startup_handoff(
    backfill: &LiveBackfillResult,
    delivery: &mut BlockDeliveryTracker,
    rec_coord: &RecoveryCoordinator,
    rec_tx: &mpsc::Sender<u64>,
    buffered_ws_headers: Vec<BlockHeaderEvent>,
    shutdown_rx: &mut watch::Receiver<bool>,
    telemetry: Option<&TelemetrySink>,
) -> Result<Option<BlockHeaderEvent>> {
    for &blk in &backfill.succeeded_blocks {
        rec_coord.mark_realtime_scanned(blk).await;
    }
    for &blk in &backfill.failed_blocks {
        let _ = rec_coord
            .enqueue_lossless(blk, rec_tx, shutdown_rx, telemetry)
            .await?;
    }

    delivery.last_seen_block = Some(backfill.reconciled_head);

    let mut latest_post_head: Option<BlockHeaderEvent> = None;
    for ev in buffered_ws_headers {
        if ev.block_number <= backfill.reconciled_head {
            continue;
        }
        match &latest_post_head {
            Some(cur) if ev.block_number >= cur.block_number => latest_post_head = Some(ev),
            None => latest_post_head = Some(ev),
            _ => {}
        }
    }

    let Some(ev) = latest_post_head else {
        return Ok(None);
    };
    match delivery.on_header(ev.block_number) {
        BlockDeliveryAction::IgnoreDuplicate | BlockDeliveryAction::ProcessOutOfOrder => Ok(None),
        BlockDeliveryAction::ProcessRealtime => Ok(Some(ev)),
        BlockDeliveryAction::RecoverAndProcess {
            missed_blocks,
            unrecovered_count,
        } => {
            let first_missing_block = ev
                .block_number
                .saturating_sub(missed_blocks.len() as u64 + unrecovered_count);
            emit_telemetry(
                telemetry,
                PipelineTelemetryEvent::BlockDeliveryIssue {
                    kind: "BLOCK_GAP",
                    block_number: ev.block_number,
                    expected_block: first_missing_block,
                    first_missing_block,
                    missing_count: missed_blocks.len() as u64 + unrecovered_count,
                    unrecovered_count,
                },
            );
            for &missed in &missed_blocks {
                let _ = rec_coord
                    .enqueue_lossless(missed, rec_tx, shutdown_rx, telemetry)
                    .await?;
            }
            Ok(Some(ev))
        }
    }
}

pub async fn run_monitor(
    cfg: SystemConfig,
    watchlist: Vec<WatchedPair>,
    tx: mpsc::Sender<ArbitrageSignal>,
    mut shutdown_rx: watch::Receiver<bool>,
    latest_block_tx: watch::Sender<u64>,
    telemetry: Option<TelemetrySink>,
    checkpoint_handle: Option<CheckpointPersistenceHandle>,
) -> Result<()> {
    if let (Some(from_blk), Some(to_blk)) = (cfg.acquisition_from_block, cfg.acquisition_to_block) {
        let url = cfg.rpc_url.parse().context("Invalid RPC_URL")?;
        let provider = ProviderBuilder::new().on_http(url);
        let rpc_scheduler = Arc::new(GlobalRpcScheduler::new(
            cfg.multicall_max_concurrent,
            cfg.multicall_pace_ms,
            telemetry.as_ref().map(|t| Arc::clone(&t.1)),
        ));
        let owned_worker = if checkpoint_handle.is_none() {
            Some(CheckpointPersistenceWorker::spawn(&cfg.tax_db_path, 256)?)
        } else {
            None
        };
        let cp_handle = match (&checkpoint_handle, &owned_worker) {
            (Some(h), _) => h.clone(),
            (None, Some(w)) => w.handle()?,
            (None, None) => unreachable!(),
        };
        let res = run_resumable_acquisition_range(
            &cfg.tax_db_path,
            &cp_handle,
            8453,
            &cfg.acquisition_dataset_kind,
            from_blk,
            to_blk,
            &mut shutdown_rx,
            telemetry.as_ref(),
            |blk| {
                let prov = &provider;
                let cfg_ref = &cfg;
                let wl_ref = &watchlist;
                let sig_tx = &tx;
                let telem_ref = telemetry.as_ref();
                let sched = &rpc_scheduler;
                let blk_tx = &latest_block_tx;
                async move {
                    let (scanned_blk, _, _) = scan_watchlist(
                        prov,
                        blk,
                        Some(BlockId::number(blk)),
                        None,
                        false,
                        ScanMode::ExactBlock,
                        cfg_ref,
                        wl_ref,
                        sig_tx,
                        telem_ref,
                        sched,
                    )
                    .await?;
                    let _ = blk_tx.send(scanned_blk.max(blk));
                    Ok(())
                }
            },
        )
        .await;
        drop(cp_handle);
        if let Some(w) = owned_worker {
            let drain_res = w.shutdown_and_drain();
            res?;
            drain_res?;
        } else {
            res?;
        }
        return Ok(());
    }
    if let Some(ws_url) = &cfg.ws_url {
        let mut consecutive_short_disconnects: u32 = 0;
        loop {
            if *shutdown_rx.borrow() {
                return Ok(());
            }
            let started = Instant::now();
            match run_ws_monitor(
                ws_url,
                &cfg,
                &watchlist,
                &tx,
                &mut shutdown_rx,
                &latest_block_tx,
                telemetry.as_ref(),
                checkpoint_handle.as_ref(),
            )
            .await
            {
                Ok(_) => warn!(
                    "Monitor WebSocket stream ended; reconnecting in {}ms",
                    cfg.poll_interval_ms
                ),
                Err(e) => warn!(
                    "Monitor WebSocket disconnected ({e:#}); reconnecting in {}ms",
                    cfg.poll_interval_ms
                ),
            }
            if *shutdown_rx.borrow() {
                return Ok(());
            }
            if started.elapsed() < Duration::from_secs(60) {
                consecutive_short_disconnects += 1;
            } else {
                consecutive_short_disconnects = 0;
            }
            if consecutive_short_disconnects >= 3 {
                warn!(
                    "WebSocket unstable on public RPC; falling back to HTTP polling ({})",
                    cfg.rpc_url
                );
                break;
            }
            sleep(Duration::from_millis(cfg.poll_interval_ms)).await;
        }
    }

    let url = cfg.rpc_url.parse().context("Invalid RPC_URL")?;
    let provider = ProviderBuilder::new().on_http(url);
    let rpc_scheduler = Arc::new(GlobalRpcScheduler::new(
        cfg.multicall_max_concurrent,
        cfg.multicall_pace_ms,
        telemetry.as_ref().map(|t| Arc::clone(&t.1)),
    ));
    info!(
        rpc = %cfg.rpc_url,
        pairs = watchlist.len(),
        multicall3 = %cfg.multicall3,
        "Monitor running in Multicall3 batched HTTP mode"
    );

    let mut poll_count: u64 = 0;
    loop {
        if *shutdown_rx.borrow() {
            info!("Monitor received shutdown signal; exiting");
            break;
        }
        poll_count += 1;
        let started = Instant::now();
        match scan_watchlist(
            &provider,
            0,
            None,
            None,
            false,
            ScanMode::LatestState,
            &cfg,
            &watchlist,
            &tx,
            telemetry.as_ref(),
            &rpc_scheduler,
        )
        .await
        {
            Ok((blk, best_spread_bps, best_label)) => {
                if blk > 0 {
                    let _ = latest_block_tx.send(blk);
                }
                if poll_count == 1 || poll_count % 5 == 0 {
                    info!(
                        poll = poll_count,
                        block = blk,
                        pairs = watchlist.len(),
                        best_pair = %best_label,
                        best_spread_bps = format!("{best_spread_bps:.2}"),
                        "Monitor HTTP heartbeat"
                    );
                }
            }
            Err(e) => error!("Monitor HTTP scan error: {e:#}"),
        }
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let wait_ms = cfg.poll_interval_ms.saturating_sub(elapsed_ms).max(200);
        sleep(Duration::from_millis(wait_ms)).await;
    }
    Ok(())
}

async fn run_ws_monitor(
    ws_url: &str,
    cfg: &SystemConfig,
    watchlist: &[WatchedPair],
    tx: &mpsc::Sender<ArbitrageSignal>,
    shutdown_rx: &mut watch::Receiver<bool>,
    latest_block_tx: &watch::Sender<u64>,
    telemetry: Option<&TelemetrySink>,
    checkpoint_handle: Option<&CheckpointPersistenceHandle>,
) -> Result<()> {
    let provider = ProviderBuilder::new()
        .on_ws(WsConnect::new(ws_url))
        .await
        .context("Failed to connect monitor WebSocket")?;

    let http_url = cfg.rpc_url.parse().context("Invalid RPC_URL")?;
    let http_provider = ProviderBuilder::new().on_http(http_url);

    // 1. Subscribe to WebSocket newHeads FIRST and buffer incoming headers while backfill runs
    let mut sub = provider
        .subscribe_blocks()
        .await
        .context("Failed to subscribe to newHeads")?;

    info!(ws = %ws_url, rpc = %cfg.rpc_url, pairs = watchlist.len(), "Monitor subscribed to live L2 blocks");

    let (blk_tx, blk_rx) = mpsc::channel::<BlockHeaderEvent>(BLOCK_HEADER_QUEUE_CAPACITY);
    let rpc_scheduler = Arc::new(GlobalRpcScheduler::new(
        cfg.multicall_max_concurrent,
        cfg.multicall_pace_ms,
        telemetry.map(|t| Arc::clone(&t.1)),
    ));
    let block_queue_dropped = Arc::new(AtomicU64::new(0));
    let dropped_ref = Arc::clone(&block_queue_dropped);
    let telem_clone = telemetry.cloned();

    let recv_handle = tokio::spawn(async move {
        while let Ok(header) = sub.recv().await {
            if let Some(t) = &telem_clone {
                t.1.ws_headers_received.fetch_add(1, Ordering::Relaxed);
            }
            let ev = BlockHeaderEvent {
                block_number: header.number,
                provider_timestamp_secs: Some(header.timestamp),
                ws_received_at: Instant::now(),
            };
            if blk_tx.try_send(ev).is_ok() {
                if let Some(t) = &telem_clone {
                    t.1.ws_headers_enqueued.fetch_add(1, Ordering::Relaxed);
                }
            } else {
                dropped_ref.fetch_add(1, Ordering::Relaxed);
                if let Some(t) = &telem_clone {
                    emit_telemetry(
                        Some(t),
                        PipelineTelemetryEvent::BlockDeliveryIssue {
                            kind: "QUEUE_OVERFLOW_DROPPED",
                            block_number: header.number,
                            expected_block: header.number,
                            first_missing_block: header.number,
                            missing_count: 1,
                            unrecovered_count: 0,
                        },
                    );
                }
            }
        }
    });

    let rec_http = http_provider.clone();
    let rec_cfg = cfg.clone();
    let rec_watchlist = watchlist.to_vec();
    let rec_tx_sig = tx.clone();
    let rec_telem = telemetry.cloned();
    let rec_sched = Arc::clone(&rpc_scheduler);

    run_ws_monitor_lifecycle(
        cfg,
        RECOVERY_QUEUE_CAPACITY,
        checkpoint_handle,
        latest_block_tx,
        shutdown_rx,
        telemetry,
        block_queue_dropped,
        recv_handle,
        blk_rx,
        || async {
            http_provider
                .get_block_number()
                .await
                .context("Failed to fetch chain head for live checkpoint baseline/backfill")
        },
        |blk, ws_timing| {
            let prov = &http_provider;
            let sig_tx = tx;
            let sched = &rpc_scheduler;
            async move {
                scan_watchlist(
                    prov,
                    blk,
                    Some(BlockId::number(blk)),
                    ws_timing,
                    false,
                    ScanMode::ExactBlock,
                    cfg,
                    watchlist,
                    sig_tx,
                    telemetry,
                    sched,
                )
                .await
            }
        },
        move |blk, bid| {
            let prov = rec_http.clone();
            let cfg_c = rec_cfg.clone();
            let wl_c = rec_watchlist.clone();
            let sig_tx_c = rec_tx_sig.clone();
            let telem_c = rec_telem.clone();
            let sched_c = Arc::clone(&rec_sched);
            async move {
                scan_watchlist(
                    &prov,
                    blk,
                    Some(bid),
                    None,
                    true,
                    ScanMode::ExactBlock,
                    &cfg_c,
                    &wl_c,
                    &sig_tx_c,
                    telem_c.as_ref(),
                    &sched_c,
                )
                .await
                .map(|_| ())
            }
        },
    )
    .await
}

/// Shared production WebSocket monitor lifecycle with structured task supervision:
/// - `recv_handle` and `rec_handle` are spawned before HTTP head fetch, backfill, and startup handoff.
/// - Every exit path (startup failure, recovery worker error/panic, WS termination, or shutdown)
///   stops and joins both tasks, preserving the original error while reporting cleanup failures.
#[allow(clippy::too_many_arguments)]
async fn run_ws_monitor_lifecycle<FHead, FutHead, FScan, FutScan, FRec, FutRec>(
    cfg: &SystemConfig,
    rec_capacity: usize,
    checkpoint_handle: Option<&CheckpointPersistenceHandle>,
    latest_block_tx: &watch::Sender<u64>,
    shutdown_rx: &mut watch::Receiver<bool>,
    telemetry: Option<&TelemetrySink>,
    block_queue_dropped: Arc<AtomicU64>,
    recv_handle: tokio::task::JoinHandle<()>,
    mut blk_rx: mpsc::Receiver<BlockHeaderEvent>,
    fetch_head: FHead,
    mut scan_realtime: FScan,
    scan_recovery: FRec,
) -> Result<()>
where
    FHead: FnOnce() -> FutHead,
    FutHead: std::future::Future<Output = Result<u64>>,
    FScan: FnMut(u64, Option<(Instant, u64, Instant)>) -> FutScan,
    FutScan: std::future::Future<Output = Result<(u64, f64, String)>>,
    FRec: FnMut(u64, BlockId) -> FutRec + Send + 'static,
    FutRec: std::future::Future<Output = Result<()>> + Send,
{
    let (rec_tx, rec_rx) = mpsc::channel::<u64>(rec_capacity.max(1));
    let mut rec_tx_opt = Some(rec_tx);
    let rec_coord = Arc::new(RecoveryCoordinator::new(MAX_SCANNED_RETAIN));

    // Spawn the bounded recovery worker BEFORE backfill/reconcile_startup_handoff
    // so startup backlogs exceeding rec_capacity never deadlock.
    let (stream_start_tx, stream_start_rx) = watch::channel::<Option<u64>>(None);
    let rec_handle = spawn_recovery_worker(
        cfg.acquisition_dataset_kind.clone(),
        telemetry.cloned(),
        Arc::clone(&rec_coord),
        checkpoint_handle.cloned(),
        stream_start_rx,
        rec_rx,
        shutdown_rx.clone(),
        scan_recovery,
    );

    let mut recv_handle_opt = Some(recv_handle);
    let mut rec_handle_opt = Some(rec_handle);

    let body_res: Result<()> = async {
        let mut delivery = BlockDeliveryTracker::default();
        let mut live_stream_start: Option<u64> = None;
        let mut pending_startup_ev: Option<BlockHeaderEvent> = None;

        if let Some(cp_handle) = checkpoint_handle {
            let head_blk = fetch_head().await?;
            let _ = latest_block_tx.send(head_blk);
            let backfill = prepare_and_backfill_live_stream(
                &cfg.tax_db_path,
                cp_handle,
                8453,
                &cfg.acquisition_dataset_kind,
                head_blk,
                shutdown_rx,
                telemetry,
                |blk| {
                    let fut = scan_realtime(blk, None);
                    async move {
                        fut.await?;
                        Ok(())
                    }
                },
            )
            .await?;
            live_stream_start = Some(backfill.stream_start);
            let _ = stream_start_tx.send(Some(backfill.stream_start));

            let mut buffered_ws_headers = Vec::new();
            while let Ok(ev) = blk_rx.try_recv() {
                buffered_ws_headers.push(ev);
            }
            let rec_tx_ref = rec_tx_opt
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("Recovery channel missing during startup handoff"))?;
            pending_startup_ev = reconcile_startup_handoff(
                &backfill,
                &mut delivery,
                &rec_coord,
                rec_tx_ref,
                buffered_ws_headers,
                shutdown_rx,
                telemetry,
            )
            .await?;
        } else {
            let _ = stream_start_tx.send(Some(0));
        }

        let mut blocks_seen: u64 = 0;
        if let Some(ev) = pending_startup_ev.take() {
            let consumed_at = Instant::now();
            let ws_rx_to_consume_us = consumed_at
                .saturating_duration_since(ev.ws_received_at)
                .as_micros() as u64;
            let _ = latest_block_tx.send(ev.block_number);
            blocks_seen += 1;
            let scan_res = scan_realtime(
                ev.block_number,
                Some((ev.ws_received_at, ws_rx_to_consume_us, consumed_at)),
            )
            .await;
            let rec_tx_ref = rec_tx_opt
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("Recovery channel missing during startup scan"))?;
            handle_exact_block_scan_outcome(
                ev.block_number,
                scan_res.map(|(blk, _, _)| blk),
                &rec_coord,
                rec_tx_ref,
                checkpoint_handle,
                live_stream_start,
                cfg,
                latest_block_tx,
                shutdown_rx,
                telemetry,
            )
            .await?;
        }

        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                rec_res = async {
                    match rec_handle_opt.as_mut() {
                        Some(h) => h.await,
                        None => std::future::pending().await,
                    }
                }, if rec_handle_opt.is_some() => {
                    rec_handle_opt = None;
                    match rec_res {
                        Ok(Ok(())) => {
                            if *shutdown_rx.borrow() {
                                break;
                            }
                            anyhow::bail!("Recovery worker exited unexpectedly while monitor was active");
                        }
                        Ok(Err(e)) => return Err(e),
                        Err(join_err) => anyhow::bail!("Recovery worker panicked: {join_err}"),
                    }
                }
                maybe_ev = blk_rx.recv() => {
                    let Some(first_ev) = maybe_ev else {
                        break;
                    };
                    let (ev, coalesced_skipped) = coalesce_to_latest_header(first_ev, &mut blk_rx);
                    if coalesced_skipped > 0 {
                        emit_telemetry(telemetry, PipelineTelemetryEvent::HeadersCoalesced {
                            skipped_count: coalesced_skipped,
                            latest_block_number: ev.block_number,
                        });
                    }
                    if ev.block_number == 0 {
                        continue;
                    }
                    let consumed_at = Instant::now();

                    match delivery.on_header(ev.block_number) {
                        BlockDeliveryAction::IgnoreDuplicate => {
                            emit_telemetry(telemetry, PipelineTelemetryEvent::BlockDeliveryIssue {
                                kind: "DUPLICATE_HEADER",
                                block_number: ev.block_number,
                                expected_block: ev.block_number + 1,
                                first_missing_block: ev.block_number,
                                missing_count: 0,
                                unrecovered_count: 0,
                            });
                            continue;
                        }
                        BlockDeliveryAction::ProcessOutOfOrder => {
                            emit_telemetry(telemetry, PipelineTelemetryEvent::BlockDeliveryIssue {
                                kind: "OUT_OF_ORDER_HEADER",
                                block_number: ev.block_number,
                                expected_block: delivery.last_seen_block.unwrap_or(ev.block_number) + 1,
                                first_missing_block: ev.block_number,
                                missing_count: 0,
                                unrecovered_count: 0,
                            });
                            continue;
                        }
                        BlockDeliveryAction::RecoverAndProcess { missed_blocks, unrecovered_count } => {
                            let _ = latest_block_tx.send(ev.block_number);
                            warn!(
                                block = ev.block_number,
                                recovering = ?missed_blocks,
                                unrecovered_count,
                                "Block gap detected; running bounded historical recovery"
                            );
                            let first_missing_block = ev.block_number.saturating_sub(missed_blocks.len() as u64 + unrecovered_count);
                            emit_telemetry(telemetry, PipelineTelemetryEvent::BlockDeliveryIssue {
                                kind: "BLOCK_GAP",
                                block_number: ev.block_number,
                                expected_block: first_missing_block,
                                first_missing_block,
                                missing_count: missed_blocks.len() as u64 + unrecovered_count,
                                unrecovered_count,
                            });
                            let rec_tx_ref = rec_tx_opt
                                .as_ref()
                                .ok_or_else(|| anyhow::anyhow!("Recovery channel missing during gap enqueue"))?;
                            for &missed in &missed_blocks {
                                let _ = rec_coord
                                    .enqueue_lossless(missed, rec_tx_ref, shutdown_rx, telemetry)
                                    .await?;
                            }
                        }
                        BlockDeliveryAction::ProcessRealtime => {
                            let _ = latest_block_tx.send(ev.block_number);
                        }
                    }

                    blocks_seen += 1;
                    let ws_rx_to_consume_us = consumed_at
                        .saturating_duration_since(ev.ws_received_at)
                        .as_micros() as u64;
                    let scan_res = scan_realtime(
                        ev.block_number,
                        Some((ev.ws_received_at, ws_rx_to_consume_us, consumed_at)),
                    )
                    .await;
                    let rec_tx_ref = rec_tx_opt
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("Recovery channel missing during realtime scan"))?;
                    match scan_res {
                        Ok((blk, best_spread_bps, best_label)) => {
                            handle_exact_block_scan_outcome(
                                ev.block_number,
                                Ok(blk),
                                &rec_coord,
                                rec_tx_ref,
                                checkpoint_handle,
                                live_stream_start,
                                cfg,
                                latest_block_tx,
                                shutdown_rx,
                                telemetry,
                            )
                            .await?;
                            if blocks_seen == 1 || blocks_seen % 5 == 0 {
                                info!(
                                    block = blk,
                                    blocks_seen,
                                    gaps = delivery.gaps,
                                    rec_ok = delivery.recovery_successes,
                                    rec_fail = delivery.recovery_failures,
                                    unrec = delivery.unrecovered_blocks_total,
                                    ooo = delivery.out_of_order,
                                    dropped_headers = block_queue_dropped.load(Ordering::Relaxed),
                                    best_pair = %best_label,
                                    best_spread_bps = format!("{best_spread_bps:.2}"),
                                    "Monitor WS heartbeat"
                                );
                            }
                        }
                        Err(e) => {
                            handle_exact_block_scan_outcome(
                                ev.block_number,
                                Err(e),
                                &rec_coord,
                                rec_tx_ref,
                                checkpoint_handle,
                                live_stream_start,
                                cfg,
                                latest_block_tx,
                                shutdown_rx,
                                telemetry,
                            )
                            .await?;
                        }
                    }
                }
            }
        }
        Ok(())
    }
    .await;

    // Centralized structured cleanup: always stop and join both tasks on every exit path.
    let mut cleanup_err: Option<anyhow::Error> = None;
    if let Some(h) = recv_handle_opt.take() {
        h.abort();
        if let Err(join_err) = tokio::time::timeout(Duration::from_secs(2), h).await {
            cleanup_err = Some(anyhow::anyhow!(
                "WebSocket receiver task did not stop within timeout: {join_err}"
            ));
        }
    }
    drop(rec_tx_opt.take());
    if let Some(mut h) = rec_handle_opt.take() {
        match tokio::time::timeout(Duration::from_secs(5), &mut h).await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(e))) => {
                if cleanup_err.is_none() {
                    cleanup_err = Some(e);
                }
            }
            Ok(Err(join_err)) => {
                if cleanup_err.is_none() {
                    cleanup_err = Some(anyhow::anyhow!("Recovery worker panicked: {join_err}"));
                }
            }
            Err(_) => {
                h.abort();
                let _ = tokio::time::timeout(Duration::from_secs(1), h).await;
                if cleanup_err.is_none() {
                    cleanup_err = Some(anyhow::anyhow!(
                        "Recovery worker did not stop within shutdown timeout"
                    ));
                }
            }
        }
    }

    match (body_res, cleanup_err) {
        (Err(orig), Some(clean)) => Err(orig.context(format!("Also cleanup failed: {clean:#}"))),
        (Err(orig), None) => Err(orig),
        (Ok(()), Some(clean)) => Err(clean),
        (Ok(()), None) => Ok(()),
    }
}

fn coalesce_to_latest_header(
    first: BlockHeaderEvent,
    rx: &mut mpsc::Receiver<BlockHeaderEvent>,
) -> (BlockHeaderEvent, u64) {
    let mut latest = first;
    let mut skipped = 0_u64;
    while let Ok(next) = rx.try_recv() {
        skipped += 1;
        if next.block_number >= latest.block_number {
            latest = next;
        }
    }
    (latest, skipped)
}

#[derive(Default)]
struct RecoveryState {
    pending: HashSet<u64>,
    in_flight: HashSet<u64>,
    scanned: BTreeSet<u64>,
}

impl RecoveryState {
    fn insert_scanned(&mut self, blk: u64, max_retain: usize) {
        self.scanned.insert(blk);
        while self.scanned.len() > max_retain {
            if let Some(&oldest) = self.scanned.iter().next() {
                self.scanned.remove(&oldest);
            } else {
                break;
            }
        }
    }
}

/// Processes a single recovery block: separates scan success from durable checkpoint confirmation.
/// Never marks `missed` scanned in `rec_coord` unless both the scan and required checkpoint
/// persistence succeed; propagates persistence errors and handles mid-scan cancellation safely.
#[allow(clippy::too_many_arguments)]
async fn process_recovery_block<F, Fut>(
    missed: u64,
    rec_delivery: &mut BlockDeliveryTracker,
    rec_coord: &RecoveryCoordinator,
    checkpoint_handle: Option<&CheckpointPersistenceHandle>,
    stream_start: Option<u64>,
    dataset_kind: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
    telemetry: Option<&TelemetrySink>,
    scan_fn: F,
) -> Result<bool>
where
    F: FnMut(u64, BlockId) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    if !rec_coord.try_start_work(missed, telemetry).await {
        return Ok(false);
    }

    let missed_slice = [missed];
    let scan_ok = tokio::select! {
        _ = shutdown_rx.changed() => {
            if *shutdown_rx.borrow() {
                rec_coord.finish_work(missed, false, telemetry).await;
                return Ok(false);
            }
            false
        }
        outcomes = recover_missed_blocks_with(rec_delivery, &missed_slice, telemetry, scan_fn) => {
            outcomes.first().map(|&(_, ok)| ok).unwrap_or(false)
        }
    };

    if !scan_ok {
        rec_coord.finish_work(missed, false, telemetry).await;
        return Ok(false);
    }

    if let Some(cp) = checkpoint_handle {
        let Some(start) = stream_start else {
            rec_coord.finish_work(missed, false, telemetry).await;
            anyhow::bail!(
                "Recovery checkpoint persistence requested for block {missed} before live_stream_start was initialized"
            );
        };
        if missed >= start {
            if let Err(e) = enqueue_checkpoint_lossless_confirmed(
                cp,
                8453,
                dataset_kind,
                start,
                OPEN_ENDED_RANGE_END,
                missed,
            )
            .await
            {
                error!(
                    block = missed,
                    error = %e,
                    "Direct recovery checkpoint persistence failed; block NOT marked scanned"
                );
                rec_coord.finish_work(missed, false, telemetry).await;
                return Err(e);
            }
        }
    }

    rec_coord.finish_work(missed, true, telemetry).await;
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn spawn_recovery_worker<FRec, FutRec>(
    dataset_kind: String,
    telemetry: Option<TelemetrySink>,
    rec_coord: Arc<RecoveryCoordinator>,
    checkpoint_handle: Option<CheckpointPersistenceHandle>,
    stream_start_rx: watch::Receiver<Option<u64>>,
    mut rec_rx: mpsc::Receiver<u64>,
    mut shutdown_rx: watch::Receiver<bool>,
    mut scan_recovery: FRec,
) -> tokio::task::JoinHandle<Result<()>>
where
    FRec: FnMut(u64, BlockId) -> FutRec + Send + 'static,
    FutRec: std::future::Future<Output = Result<()>> + Send,
{
    tokio::spawn(async move {
        let mut rec_delivery = BlockDeliveryTracker::default();
        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                maybe_blk = rec_rx.recv() => {
                    let Some(missed) = maybe_blk else {
                        break;
                    };
                    let start = *stream_start_rx.borrow();
                    let telem_ref = telemetry.as_ref();
                    let _ = process_recovery_block(
                        missed,
                        &mut rec_delivery,
                        &rec_coord,
                        checkpoint_handle.as_ref(),
                        start,
                        &dataset_kind,
                        &mut shutdown_rx,
                        telem_ref,
                        |blk, bid| scan_recovery(blk, bid),
                    )
                    .await?;
                }
            }
        }
        Ok(())
    })
}

/// Handles exact-block scan outcomes for both startup-handoff and ordinary realtime WS scans:
/// - On success: marks the block scanned in `rec_coord` and checkpoints it directly.
/// - On failure: classifies and emits `BlockScanFailed` without marking scanned/checkpointed,
///   and schedules the block through the lossless recovery coordinator so later headers cannot hide it.
#[allow(clippy::too_many_arguments)]
async fn handle_exact_block_scan_outcome(
    block_number: u64,
    scan_res: Result<u64>,
    rec_coord: &RecoveryCoordinator,
    rec_tx: &mpsc::Sender<u64>,
    checkpoint_handle: Option<&CheckpointPersistenceHandle>,
    live_stream_start: Option<u64>,
    cfg: &SystemConfig,
    latest_block_tx: &watch::Sender<u64>,
    shutdown_rx: &mut watch::Receiver<bool>,
    telemetry: Option<&TelemetrySink>,
) -> Result<()> {
    match scan_res {
        Ok(blk) => {
            if let (Some(cp), Some(start)) = (checkpoint_handle, live_stream_start) {
                if block_number >= start {
                    enqueue_checkpoint_lossless_confirmed(
                        cp,
                        8453,
                        &cfg.acquisition_dataset_kind,
                        start,
                        OPEN_ENDED_RANGE_END,
                        block_number,
                    )
                    .await?;
                }
            }
            rec_coord.mark_realtime_scanned(block_number).await;
            if blk > block_number {
                let _ = latest_block_tx.send(blk);
            }
        }
        Err(e) => {
            let redacted = redact_url_credentials(&format!("{e:#}"));
            let failure_kind = classify_data_failure(&redacted);
            let summary = truncate_error_summary(&redacted, 240);
            error!(
                block = block_number,
                failure_kind = failure_kind.as_str(),
                "Monitor exact-block scan error: {summary}"
            );
            emit_telemetry(
                telemetry,
                PipelineTelemetryEvent::BlockScanFailed {
                    block_number,
                    is_recovery: false,
                    failure_kind,
                    error_summary: Some(summary),
                },
            );
            let _ = rec_coord
                .enqueue_lossless(block_number, rec_tx, shutdown_rx, telemetry)
                .await?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecoveryEnqueueStatus {
    Enqueued,
    AlreadyCoveredOrScheduled,
    QueueFull,
    ChannelClosed,
}

/// Coordinates bounded, deduplicated historical recovery state across WS and recovery worker.
struct RecoveryCoordinator {
    state: Mutex<RecoveryState>,
    max_scanned_retain: usize,
    queue_full_events: AtomicU64,
}

impl RecoveryCoordinator {
    fn new(max_scanned_retain: usize) -> Self {
        Self {
            state: Mutex::new(RecoveryState::default()),
            max_scanned_retain: max_scanned_retain.max(1),
            queue_full_events: AtomicU64::new(0),
        }
    }

    async fn try_enqueue_status(
        &self,
        blk: u64,
        tx: &mpsc::Sender<u64>,
        telemetry: Option<&TelemetrySink>,
    ) -> RecoveryEnqueueStatus {
        let mut st = self.state.lock().await;
        if st.scanned.contains(&blk) || st.pending.contains(&blk) || st.in_flight.contains(&blk) {
            return RecoveryEnqueueStatus::AlreadyCoveredOrScheduled;
        }
        match tx.try_send(blk) {
            Ok(()) => {
                st.pending.insert(blk);
                let queued = st.pending.len();
                let in_flight = st.in_flight.len();
                drop(st);
                emit_telemetry(
                    telemetry,
                    PipelineTelemetryEvent::RecoveryBacklogUpdated {
                        enqueued_block: Some(blk),
                        dropped_block: None,
                        queued,
                        in_flight,
                        backlog_total: queued + in_flight,
                    },
                );
                RecoveryEnqueueStatus::Enqueued
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                let qf = self.queue_full_events.fetch_add(1, Ordering::Relaxed) + 1;
                if qf == 1 || qf % 100 == 0 {
                    warn!(
                        block = blk,
                        queue_full_events = qf,
                        "Recovery queue saturated; applying cooperative async backpressure"
                    );
                }
                RecoveryEnqueueStatus::QueueFull
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                let queued = st.pending.len();
                let in_flight = st.in_flight.len();
                drop(st);
                emit_telemetry(
                    telemetry,
                    PipelineTelemetryEvent::RecoveryBacklogUpdated {
                        enqueued_block: None,
                        dropped_block: Some(blk),
                        queued,
                        in_flight,
                        backlog_total: queued + in_flight,
                    },
                );
                RecoveryEnqueueStatus::ChannelClosed
            }
        }
    }

    #[cfg(test)]
    async fn try_enqueue(
        &self,
        blk: u64,
        tx: &mpsc::Sender<u64>,
        telemetry: Option<&TelemetrySink>,
    ) -> bool {
        matches!(
            self.try_enqueue_status(blk, tx, telemetry).await,
            RecoveryEnqueueStatus::Enqueued
        )
    }

    /// Losslessly schedules `blk` for recovery: deduplicates already-covered/pending/in-flight blocks,
    /// yields cooperatively on bounded queue saturation without dropping blocks or blocking Tokio OS threads,
    /// can be interrupted immediately by `shutdown_rx`, and returns `Err` if the recovery channel closes.
    async fn enqueue_lossless(
        &self,
        blk: u64,
        tx: &mpsc::Sender<u64>,
        shutdown_rx: &mut watch::Receiver<bool>,
        telemetry: Option<&TelemetrySink>,
    ) -> Result<bool> {
        loop {
            if *shutdown_rx.borrow() {
                anyhow::bail!("Shutdown requested while scheduling recovery for block {blk}");
            }
            match self.try_enqueue_status(blk, tx, telemetry).await {
                RecoveryEnqueueStatus::Enqueued => return Ok(true),
                RecoveryEnqueueStatus::AlreadyCoveredOrScheduled => return Ok(false),
                RecoveryEnqueueStatus::QueueFull => {
                    tokio::select! {
                        _ = shutdown_rx.changed() => {
                            if *shutdown_rx.borrow() {
                                anyhow::bail!("Shutdown requested while waiting for recovery queue capacity for block {blk}");
                            }
                        }
                        _ = tokio::time::sleep(Duration::from_millis(1)) => {}
                    }
                }
                RecoveryEnqueueStatus::ChannelClosed => {
                    anyhow::bail!("Recovery channel closed while scheduling block {blk}");
                }
            }
        }
    }

    async fn try_start_work(&self, blk: u64, telemetry: Option<&TelemetrySink>) -> bool {
        let mut st = self.state.lock().await;
        st.pending.remove(&blk);
        if st.scanned.contains(&blk) || st.in_flight.contains(&blk) {
            let queued = st.pending.len();
            let in_flight = st.in_flight.len();
            drop(st);
            emit_telemetry(
                telemetry,
                PipelineTelemetryEvent::RecoveryBacklogUpdated {
                    enqueued_block: None,
                    dropped_block: None,
                    queued,
                    in_flight,
                    backlog_total: queued + in_flight,
                },
            );
            return false;
        }
        st.in_flight.insert(blk);
        let queued = st.pending.len();
        let in_flight = st.in_flight.len();
        drop(st);
        emit_telemetry(
            telemetry,
            PipelineTelemetryEvent::RecoveryBacklogUpdated {
                enqueued_block: None,
                dropped_block: None,
                queued,
                in_flight,
                backlog_total: queued + in_flight,
            },
        );
        true
    }

    async fn finish_work(&self, blk: u64, succeeded: bool, telemetry: Option<&TelemetrySink>) {
        let mut st = self.state.lock().await;
        st.in_flight.remove(&blk);
        if succeeded {
            st.insert_scanned(blk, self.max_scanned_retain);
        }
        let queued = st.pending.len();
        let in_flight = st.in_flight.len();
        drop(st);
        emit_telemetry(
            telemetry,
            PipelineTelemetryEvent::RecoveryBacklogUpdated {
                enqueued_block: None,
                dropped_block: None,
                queued,
                in_flight,
                backlog_total: queued + in_flight,
            },
        );
    }

    async fn mark_realtime_scanned(&self, blk: u64) {
        let mut st = self.state.lock().await;
        st.insert_scanned(blk, self.max_scanned_retain);
    }
}

#[derive(Default)]
struct PacerState {
    next_allowed: Option<Instant>,
    last_actual_start: Option<Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RpcPriority {
    Realtime,
    Recovery,
}

struct AtomicDecGuard<'a> {
    counter: &'a AtomicUsize,
    notify: Option<&'a Notify>,
}

impl Drop for AtomicDecGuard<'_> {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::Release);
        if let Some(n) = self.notify {
            n.notify_waiters();
        }
    }
}

struct RpcSlotPermit<'a> {
    _permit: Option<SemaphorePermit<'a>>,
    _in_flight_guard: AtomicDecGuard<'a>,
}

/// Global RPC scheduler shared across realtime and recovery paths.
/// Coordinates concurrency (`Semaphore`), priority-aware recovery throttling
/// (realtime always preempts queued recovery; recovery is capped to `max_rec_concurrent`),
/// and request-start pacing (`Mutex<PacerState>`) without holding a permit during sleep.
struct GlobalRpcScheduler {
    sem: Semaphore,
    max_rec_concurrent: usize,
    pace: Duration,
    pacer: Mutex<PacerState>,
    rt_waiting: AtomicUsize,
    rt_in_flight: AtomicUsize,
    rec_in_flight: AtomicUsize,
    notify: Notify,
    counters: Option<Arc<TelemetryCounters>>,
}

impl GlobalRpcScheduler {
    fn new(max_concurrent: usize, pace_ms: u64, counters: Option<Arc<TelemetryCounters>>) -> Self {
        let max_c = max_concurrent.max(1);
        let max_rec_concurrent = if max_c >= 2 { 1 } else { 1 };
        Self {
            sem: Semaphore::new(max_c),
            max_rec_concurrent,
            pace: Duration::from_millis(pace_ms),
            pacer: Mutex::new(PacerState::default()),
            rt_waiting: AtomicUsize::new(0),
            rt_in_flight: AtomicUsize::new(0),
            rec_in_flight: AtomicUsize::new(0),
            notify: Notify::new(),
            counters,
        }
    }

    async fn acquire_rpc_slot(
        &self,
        priority: RpcPriority,
    ) -> (RpcSlotPermit<'_>, u64, u64, Option<u64>) {
        let mut total_sleep_us = 0_u64;
        let mut total_sem_wait_us = 0_u64;
        loop {
            if priority == RpcPriority::Recovery {
                // Yield to any waiting realtime work or if recovery concurrency budget is full
                while self.rt_waiting.load(Ordering::Acquire) > 0
                    || self.rec_in_flight.load(Ordering::Acquire) >= self.max_rec_concurrent
                {
                    let sem_started = Instant::now();
                    let _ = tokio::time::timeout(Duration::from_millis(25), self.notify.notified())
                        .await;
                    total_sem_wait_us =
                        total_sem_wait_us.saturating_add(sem_started.elapsed().as_micros() as u64);
                }
            }

            let rt_wait_guard = if priority == RpcPriority::Realtime {
                self.rt_waiting.fetch_add(1, Ordering::AcqRel);
                Some(AtomicDecGuard {
                    counter: &self.rt_waiting,
                    notify: Some(&self.notify),
                })
            } else {
                None
            };

            let sem_started = Instant::now();
            let permit = self.sem.acquire().await.ok();
            total_sem_wait_us =
                total_sem_wait_us.saturating_add(sem_started.elapsed().as_micros() as u64);
            drop(rt_wait_guard);

            // If a realtime request arrived while this recovery task was waiting, yield permit
            if priority == RpcPriority::Recovery && self.rt_waiting.load(Ordering::Acquire) > 0 {
                drop(permit);
                tokio::task::yield_now().await;
                continue;
            }

            let wait_until = {
                let mut st = self.pacer.lock().await;
                let now = Instant::now();
                match st.next_allowed {
                    Some(next) if next > now => Some(next),
                    _ => {
                        let interval_us = st
                            .last_actual_start
                            .map(|prev| now.saturating_duration_since(prev).as_micros() as u64);
                        st.last_actual_start = Some(now);
                        st.next_allowed = if self.pace.is_zero() {
                            None
                        } else {
                            Some(now + self.pace)
                        };
                        let in_flight_guard = match priority {
                            RpcPriority::Realtime => {
                                if let Some(c) = &self.counters {
                                    c.rt_rpc_starts.fetch_add(1, Ordering::Relaxed);
                                }
                                self.rt_in_flight.fetch_add(1, Ordering::AcqRel);
                                AtomicDecGuard {
                                    counter: &self.rt_in_flight,
                                    notify: Some(&self.notify),
                                }
                            }
                            RpcPriority::Recovery => {
                                if let Some(c) = &self.counters {
                                    c.rec_rpc_starts.fetch_add(1, Ordering::Relaxed);
                                }
                                self.rec_in_flight.fetch_add(1, Ordering::AcqRel);
                                AtomicDecGuard {
                                    counter: &self.rec_in_flight,
                                    notify: Some(&self.notify),
                                }
                            }
                        };
                        return (
                            RpcSlotPermit {
                                _permit: permit,
                                _in_flight_guard: in_flight_guard,
                            },
                            total_sleep_us,
                            total_sem_wait_us,
                            interval_us,
                        );
                    }
                }
            };

            // Release concurrency permit BEFORE sleeping so permits are never held while pacing
            drop(permit);
            if let Some(target) = wait_until {
                let sleep_started = Instant::now();
                sleep_until(tokio::time::Instant::from_std(target)).await;
                total_sleep_us =
                    total_sleep_us.saturating_add(sleep_started.elapsed().as_micros() as u64);
            }
        }
    }
}

struct BatchExecStats {
    results: Vec<IMulticall3::Result>,
    rpc_quote_us: u64,
    rate_limit_sleep_us: u64,
    semaphore_wait_us: u64,
    batch_wall_us: u64,
    rpc_request_count: u64,
    start_intervals_us: Vec<u64>,
}

async fn execute_multicall_chunks<T, P>(
    provider: &P,
    multicall_addr: Address,
    calls: Vec<IMulticall3::Call3>,
    block_id: Option<BlockId>,
    pace_ms: u64,
    priority: RpcPriority,
    scheduler: &GlobalRpcScheduler,
    telemetry: Option<&TelemetrySink>,
) -> Result<BatchExecStats>
where
    T: Transport + Clone,
    P: Provider<T>,
{
    const MAX_MULTICALL_RETRIES: u32 = 2;
    let batch_started = Instant::now();
    let chunks: Vec<Vec<IMulticall3::Call3>> = calls
        .chunks(MULTICALL_CHUNK_SIZE)
        .map(|c| c.to_vec())
        .collect();

    let mc = IMulticall3::new(multicall_addr, provider);
    let futs = chunks.into_iter().map(|chunk| {
        let mc_ref = &mc;
        async move {
            let mut total_rpc_us = 0_u64;
            let mut total_sleep_us = 0_u64;
            let mut total_sem_wait_us = 0_u64;
            let mut rpc_errors = 0_u64;
            let mut rate_limit_429s = 0_u64;
            let mut retries = 0_u64;
            let mut failure_kinds: Vec<DataFailureKind> = Vec::new();
            let mut sample_error: Option<String> = None;
            let mut req_count = 0_u64;
            let mut intervals = Vec::new();
            let mut attempt = 0_u32;

            let res = loop {
                // Global priority-aware semaphore + request-start pacing (never holds permit during sleep)
                let (permit, slot_sleep_us, sem_wait_us, interval_us) =
                    scheduler.acquire_rpc_slot(priority).await;
                total_sleep_us = total_sleep_us.saturating_add(slot_sleep_us);
                total_sem_wait_us = total_sem_wait_us.saturating_add(sem_wait_us);
                if let Some(iv) = interval_us {
                    intervals.push(iv);
                }

                req_count += 1;
                let rpc_started = Instant::now();
                let call = mc_ref.aggregate3(chunk.clone());
                let call_res = match block_id {
                    Some(bid) => call.block(bid).call().await.map(|r| r.returnData),
                    None => call.call().await.map(|r| r.returnData),
                };
                total_rpc_us =
                    total_rpc_us.saturating_add(rpc_started.elapsed().as_micros() as u64);
                drop(permit);

                match call_res {
                    Ok(data) => break Ok(data),
                    Err(e) => {
                        rpc_errors += 1;
                        let redacted = redact_url_credentials(&format!("{e:#}"));
                        let kind = classify_data_failure(&redacted);
                        if kind == DataFailureKind::RateLimited {
                            rate_limit_429s += 1;
                        }
                        failure_kinds.push(kind);
                        if sample_error.is_none() {
                            sample_error = Some(truncate_error_summary(&redacted, 240));
                        }
                        if attempt < MAX_MULTICALL_RETRIES {
                            attempt += 1;
                            retries += 1;
                            let backoff_ms = pace_ms.max(100).saturating_mul(attempt as u64);
                            let sleep_started = Instant::now();
                            sleep(Duration::from_millis(backoff_ms)).await;
                            total_sleep_us = total_sleep_us
                                .saturating_add(sleep_started.elapsed().as_micros() as u64);
                            continue;
                        }
                        break Err(e);
                    }
                }
            };
            (
                res,
                total_rpc_us,
                total_sleep_us,
                total_sem_wait_us,
                req_count,
                intervals,
                rpc_errors,
                rate_limit_429s,
                retries,
                failure_kinds,
                sample_error,
            )
        }
    });

    let chunk_results = join_all(futs).await;
    let mut flat = Vec::new();
    let mut total_rpc_us = 0_u64;
    let mut total_sleep_us = 0_u64;
    let mut total_sem_wait_us = 0_u64;
    let mut total_req_count = 0_u64;
    let mut all_intervals = Vec::new();
    let mut batch_rpc_errors = 0_u64;
    let mut batch_429s = 0_u64;
    let mut batch_retries = 0_u64;
    let mut batch_failure_kinds: Vec<DataFailureKind> = Vec::new();
    let mut batch_sample_error: Option<String> = None;
    let mut first_err = None;
    for (res, rpc_us, sleep_us, sem_wait_us, req_cnt, ivs, errs, r429s, ret, f_kinds, s_err) in
        chunk_results
    {
        total_rpc_us = total_rpc_us.max(rpc_us);
        total_sleep_us = total_sleep_us.saturating_add(sleep_us);
        total_sem_wait_us = total_sem_wait_us.saturating_add(sem_wait_us);
        total_req_count = total_req_count.saturating_add(req_cnt);
        all_intervals.extend(ivs);
        batch_rpc_errors += errs;
        batch_429s += r429s;
        batch_retries += ret;
        batch_failure_kinds.extend(f_kinds);
        if batch_sample_error.is_none() {
            batch_sample_error = s_err;
        }
        match res {
            Ok(data) => {
                if first_err.is_none() {
                    flat.extend(data);
                }
            }
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
    }
    if batch_rpc_errors > 0 || batch_429s > 0 || batch_retries > 0 {
        emit_telemetry(
            telemetry,
            PipelineTelemetryEvent::RpcBatchResult {
                rpc_errors: batch_rpc_errors,
                rate_limit_429s: batch_429s,
                retries: batch_retries,
                failure_kinds: batch_failure_kinds,
                sample_error: batch_sample_error,
            },
        );
    }
    if let Some(e) = first_err {
        return Err(e.into());
    }
    Ok(BatchExecStats {
        results: flat,
        rpc_quote_us: total_rpc_us,
        rate_limit_sleep_us: total_sleep_us,
        semaphore_wait_us: total_sem_wait_us,
        batch_wall_us: batch_started.elapsed().as_micros() as u64,
        rpc_request_count: total_req_count,
        start_intervals_us: all_intervals,
    })
}

pub async fn scan_watchlist_at_block<T, P>(
    provider: &P,
    block_number: u64,
    cfg: &SystemConfig,
    watchlist: &[WatchedPair],
) -> Result<(u64, f64, String, Vec<ArbitrageSignal>)>
where
    T: Transport + Clone,
    P: Provider<T>,
{
    let scheduler =
        GlobalRpcScheduler::new(cfg.multicall_max_concurrent, cfg.multicall_pace_ms, None);
    scan_watchlist_inner(
        provider,
        block_number,
        Some(BlockId::number(block_number)),
        None,
        false,
        ScanMode::ExactBlock,
        cfg,
        watchlist,
        None,
        &scheduler,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn scan_watchlist<T, P>(
    provider: &P,
    ws_block_hint: u64,
    block_id: Option<BlockId>,
    ws_timing: Option<(Instant, u64, Instant)>,
    is_recovery: bool,
    scan_mode: ScanMode,
    cfg: &SystemConfig,
    watchlist: &[WatchedPair],
    tx: &mpsc::Sender<ArbitrageSignal>,
    telemetry: Option<&TelemetrySink>,
    scheduler: &GlobalRpcScheduler,
) -> Result<(u64, f64, String)>
where
    T: Transport + Clone,
    P: Provider<T>,
{
    let (blk, best_bps, best_label, signals) = scan_watchlist_inner(
        provider,
        ws_block_hint,
        block_id,
        ws_timing,
        is_recovery,
        scan_mode,
        cfg,
        watchlist,
        telemetry,
        scheduler,
    )
    .await?;
    for signal in signals {
        let cap = tx.max_capacity();
        let depth = cap.saturating_sub(tx.capacity());
        let backpressure = tx.capacity() == 0;
        let send_started = Instant::now();
        let send_res = tx.send(signal).await;
        let send_wait_us = send_started.elapsed().as_micros() as u64;
        let send_failed = send_res.is_err();
        emit_telemetry(
            telemetry,
            PipelineTelemetryEvent::SignalQueued {
                queue_depth: depth,
                queue_capacity: cap,
                backpressure,
                send_wait_us,
                send_failed,
            },
        );
        if send_failed {
            break;
        }
    }
    Ok((blk, best_bps, best_label))
}

fn deduplicate_leg1_calls(routes: &[CandidateRoute]) -> (Vec<(Address, Bytes, usize)>, Vec<usize>) {
    let mut unique_calls: Vec<(Address, Bytes, usize)> = Vec::new();
    let mut call_map: HashMap<(Address, Bytes), usize> = HashMap::new();
    let mut route_to_unique_idx = Vec::with_capacity(routes.len());

    for (route_idx, rt) in routes.iter().enumerate() {
        let (target, call_data) = rt.leg1.encode_quote(
            rt.pair.base_token,
            rt.pair.quote_token,
            U256::from(rt.loan_wei),
        );
        let key = (target, call_data);
        let u_idx = if let Some(&existing) = call_map.get(&key) {
            existing
        } else {
            let idx = unique_calls.len();
            call_map.insert(key.clone(), idx);
            unique_calls.push((key.0, key.1, route_idx));
            idx
        };
        route_to_unique_idx.push(u_idx);
    }

    (unique_calls, route_to_unique_idx)
}

fn build_candidate_routes(cfg: &SystemConfig, watchlist: &[WatchedPair]) -> Vec<CandidateRoute> {
    let v3_quoter = cfg
        .uniswap_v3_quoter
        .as_deref()
        .and_then(|s| Address::from_str(s).ok());
    let v3_router = cfg
        .uniswap_v3_router
        .as_deref()
        .and_then(|s| Address::from_str(s).ok())
        .or(v3_quoter);
    let aero_router = cfg
        .aerodrome_router
        .as_deref()
        .and_then(|s| Address::from_str(s).ok());
    let aero_factory = cfg
        .aerodrome_factory
        .as_deref()
        .and_then(|s| Address::from_str(s).ok());
    let aero_cl_quoter = cfg
        .aero_cl_quoter
        .as_deref()
        .and_then(|s| Address::from_str(s).ok());
    let aero_cl_router = cfg
        .aero_cl_router
        .as_deref()
        .and_then(|s| Address::from_str(s).ok())
        .or(aero_cl_quoter);

    let mut routes = Vec::new();
    for pair in watchlist {
        for &loan_wei in &cfg.loan_sizes_wei {
            let mut v2_legs: Vec<(LegQuoter, &'static str)> = Vec::new();
            if !pair.router_a.is_zero() {
                v2_legs.push((
                    LegQuoter::V2 {
                        router: pair.router_a,
                    },
                    "V2A",
                ));
            }
            if !pair.router_b.is_zero() {
                v2_legs.push((
                    LegQuoter::V2 {
                        router: pair.router_b,
                    },
                    "V2B",
                ));
            }
            if v2_legs.len() == 2 {
                let (v2a, _) = v2_legs[0];
                let (v2b, _) = v2_legs[1];
                routes.push(CandidateRoute {
                    pair: pair.clone(),
                    leg1: v2a,
                    leg2: v2b,
                    label: format!("{} V2A->V2B", pair.symbol),
                    dir_label: "V2A->V2B",
                    loan_wei,
                });
                routes.push(CandidateRoute {
                    pair: pair.clone(),
                    leg1: v2b,
                    leg2: v2a,
                    label: format!("{} V2B->V2A", pair.symbol),
                    dir_label: "V2B->V2A",
                    loan_wei,
                });
            }

            if let (Some(q), Some(r)) = (v3_quoter, v3_router) {
                for fee in [100_u32, 500_u32, 3000_u32] {
                    let v3 = LegQuoter::V3 {
                        quoter: q,
                        router: r,
                        fee,
                    };
                    for &(v2, v2_name) in &v2_legs {
                        routes.push(CandidateRoute {
                            pair: pair.clone(),
                            leg1: v3,
                            leg2: v2,
                            label: format!("{} V3({fee})->{v2_name}", pair.symbol),
                            dir_label: "V3->V2",
                            loan_wei,
                        });
                        routes.push(CandidateRoute {
                            pair: pair.clone(),
                            leg1: v2,
                            leg2: v3,
                            label: format!("{} {v2_name}->V3({fee})", pair.symbol),
                            dir_label: "V2->V3",
                            loan_wei,
                        });
                    }

                    if let (Some(ar), Some(af)) = (aero_router, aero_factory) {
                        for stable in [false, true] {
                            let aero = LegQuoter::AeroV2 {
                                router: ar,
                                factory: af,
                                stable,
                            };
                            routes.push(CandidateRoute {
                                pair: pair.clone(),
                                leg1: aero,
                                leg2: v3,
                                label: format!("{} Aero({stable})->V3({fee})", pair.symbol),
                                dir_label: "Aero->V3",
                                loan_wei,
                            });
                            routes.push(CandidateRoute {
                                pair: pair.clone(),
                                leg1: v3,
                                leg2: aero,
                                label: format!("{} V3({fee})->Aero({stable})", pair.symbol),
                                dir_label: "V3->Aero",
                                loan_wei,
                            });
                        }
                    }

                    if let (Some(clq), Some(clr)) = (aero_cl_quoter, aero_cl_router) {
                        for ts in [1_i32, 50_i32, 100_i32, 200_i32] {
                            let acl = LegQuoter::AeroCl {
                                quoter: clq,
                                router: clr,
                                tick_spacing: ts,
                            };
                            routes.push(CandidateRoute {
                                pair: pair.clone(),
                                leg1: acl,
                                leg2: v3,
                                label: format!("{} AeroCL({ts})->V3({fee})", pair.symbol),
                                dir_label: "AeroCL->V3",
                                loan_wei,
                            });
                            routes.push(CandidateRoute {
                                pair: pair.clone(),
                                leg1: v3,
                                leg2: acl,
                                label: format!("{} V3({fee})->AeroCL({ts})", pair.symbol),
                                dir_label: "V3->AeroCL",
                                loan_wei,
                            });
                        }
                    }
                }
            }
        }
    }
    routes
}

fn deduplicate_leg2_calls(
    routes: &[CandidateRoute],
    route_to_leg1_idx: &[usize],
    decoded_unique_leg1: &[Option<U256>],
) -> (Vec<IMulticall3::Call3>, Vec<(usize, usize)>) {
    let mut unique_calls = Vec::new();
    let mut call_map: HashMap<(Address, Bytes), usize> = HashMap::new();
    let mut leg2_route_to_unique = Vec::new();

    for (idx, rt) in routes.iter().enumerate() {
        let u_idx = route_to_leg1_idx[idx];
        let Some(mid_out) = decoded_unique_leg1.get(u_idx).copied().flatten() else {
            continue;
        };
        let (target, call_data) =
            rt.leg2
                .encode_quote(rt.pair.quote_token, rt.pair.base_token, mid_out);
        let key = (target, call_data);
        let l2_u_idx = if let Some(&existing) = call_map.get(&key) {
            existing
        } else {
            let new_idx = unique_calls.len();
            call_map.insert(key.clone(), new_idx);
            unique_calls.push(IMulticall3::Call3 {
                target: key.0,
                allowFailure: true,
                callData: key.1,
            });
            new_idx
        };
        leg2_route_to_unique.push((idx, l2_u_idx));
    }

    (unique_calls, leg2_route_to_unique)
}

#[allow(clippy::too_many_arguments)]
async fn scan_watchlist_inner<T, P>(
    provider: &P,
    ws_block_hint: u64,
    block_id: Option<BlockId>,
    ws_timing: Option<(Instant, u64, Instant)>,
    is_recovery: bool,
    scan_mode: ScanMode,
    cfg: &SystemConfig,
    watchlist: &[WatchedPair],
    telemetry: Option<&TelemetrySink>,
    scheduler: &GlobalRpcScheduler,
) -> Result<(u64, f64, String, Vec<ArbitrageSignal>)>
where
    T: Transport + Clone,
    P: Provider<T>,
{
    let scan_started = Instant::now();
    let (ws_rx_to_consume_us, consume_to_scan_start_us, ws_received_at) = match ws_timing {
        Some((ws_rx, rx_to_consume, consumed_at)) => (
            Some(rx_to_consume),
            scan_started
                .saturating_duration_since(consumed_at)
                .as_micros() as u64,
            Some(ws_rx),
        ),
        None => (None, 0, None),
    };
    let multicall_addr = Address::from_str(&cfg.multicall3).context("Invalid MULTICALL3")?;
    let routes = build_candidate_routes(cfg, watchlist);
    if routes.is_empty() {
        return Ok((ws_block_hint, 0.0, String::from("none"), Vec::new()));
    }

    // Batch 1: Prepend getBlockNumber so quotes and block number are atomic on the same RPC block
    let (unique_leg1_calls, route_to_leg1_idx) = deduplicate_leg1_calls(&routes);
    let leg1_calls_total = unique_leg1_calls.len();
    let mut leg1_calls = Vec::with_capacity(leg1_calls_total + 1);
    leg1_calls.push(IMulticall3::Call3 {
        target: multicall_addr,
        allowFailure: true,
        callData: Bytes::from(IMulticall3::getBlockNumberCall {}.abi_encode()),
    });
    for (target, call_data, _) in &unique_leg1_calls {
        leg1_calls.push(IMulticall3::Call3 {
            target: *target,
            allowFailure: true,
            callData: call_data.clone(),
        });
    }

    let pace_ms = cfg.multicall_pace_ms;
    let priority = if is_recovery {
        RpcPriority::Recovery
    } else {
        RpcPriority::Realtime
    };
    let leg1_stats = execute_multicall_chunks(
        provider,
        multicall_addr,
        leg1_calls,
        block_id,
        pace_ms,
        priority,
        scheduler,
        telemetry,
    )
    .await?;
    let mut leg1_res = leg1_stats.results;
    let block_number = if let Some(blk_res) = leg1_res.first() {
        if blk_res.success {
            IMulticall3::getBlockNumberCall::abi_decode_returns(&blk_res.returnData, false)
                .ok()
                .and_then(|r| r.blockNumber.try_into().ok())
                .unwrap_or(ws_block_hint)
        } else {
            ws_block_hint
        }
    } else {
        ws_block_hint
    };
    if !leg1_res.is_empty() {
        leg1_res.remove(0);
    }

    // Batch 2: All successful Leg 2 quotes via Multicall3 (using deduplicated Leg 1 results)
    let cpu_leg1_started = Instant::now();
    let mut decoded_unique_leg1: Vec<Option<U256>> = Vec::with_capacity(leg1_calls_total);
    let mut leg1_calls_ok = 0_usize;
    for (u_idx, res) in leg1_res.iter().enumerate() {
        let mid_opt = if res.success {
            let rep_route_idx = unique_leg1_calls[u_idx].2;
            routes[rep_route_idx]
                .leg1
                .decode_amount_out(&res.returnData)
                .filter(|v| !v.is_zero())
        } else {
            None
        };
        if mid_opt.is_some() {
            leg1_calls_ok += 1;
        }
        decoded_unique_leg1.push(mid_opt);
    }

    let (leg2_calls, leg2_route_to_unique) =
        deduplicate_leg2_calls(&routes, &route_to_leg1_idx, &decoded_unique_leg1);
    let leg2_calls_raw = leg2_route_to_unique.len();
    let leg2_calls_total = leg2_calls.len();
    let cpu_leg1_us = cpu_leg1_started.elapsed().as_micros() as u64;

    if leg2_calls.is_empty() {
        emit_telemetry(
            telemetry,
            PipelineTelemetryEvent::BlockScanned {
                block_number,
                pairs: watchlist.len(),
                is_recovery,
                scan_mode,
                ws_rx_to_consume_us,
                consume_to_scan_start_us,
                rpc_quote_us: leg1_stats.rpc_quote_us,
                rate_limit_sleep_us: leg1_stats.rate_limit_sleep_us,
                semaphore_wait_us: leg1_stats.semaphore_wait_us,
                leg1_batch_wall_us: leg1_stats.batch_wall_us,
                leg2_batch_wall_us: 0,
                total_scan_wall_us: scan_started.elapsed().as_micros() as u64,
                rpc_request_count: leg1_stats.rpc_request_count,
                rpc_request_start_interval_us: leg1_stats.start_intervals_us,
                route_compute_us: cpu_leg1_us,
                prefilter_us: 0,
                leg1_calls_total,
                leg1_calls_ok,
                leg2_calls_raw: 0,
                leg2_calls_total: 0,
                leg2_calls_ok: 0,
                usable_routes: 0,
                raw_candidates: 0,
                prefiltered_candidates: 0,
                best_spread_bps: 0.0,
            },
        );
        return Ok((block_number, 0.0, String::from("none"), Vec::new()));
    }

    let leg2_stats = execute_multicall_chunks(
        provider,
        multicall_addr,
        leg2_calls,
        block_id,
        pace_ms,
        priority,
        scheduler,
        telemetry,
    )
    .await?;
    let leg2_res = leg2_stats.results;
    let rpc_quote_us = leg1_stats
        .rpc_quote_us
        .saturating_add(leg2_stats.rpc_quote_us);
    let rate_limit_sleep_us = leg1_stats
        .rate_limit_sleep_us
        .saturating_add(leg2_stats.rate_limit_sleep_us);
    let semaphore_wait_us = leg1_stats
        .semaphore_wait_us
        .saturating_add(leg2_stats.semaphore_wait_us);
    let rpc_request_count = leg1_stats
        .rpc_request_count
        .saturating_add(leg2_stats.rpc_request_count);
    let mut rpc_request_start_interval_us = leg1_stats.start_intervals_us;
    rpc_request_start_interval_us.extend(leg2_stats.start_intervals_us);

    let cpu_leg2_started = Instant::now();
    let mut best_spread_bps: f64 = f64::NEG_INFINITY;
    let mut best_label = String::from("none");
    let mut decoded_unique_leg2: Vec<Option<U256>> = Vec::with_capacity(leg2_res.len());
    let mut leg2_calls_ok = 0_usize;
    let mut leg2_rep_route: Vec<Option<usize>> = vec![None; leg2_res.len()];
    for &(route_idx, l2_u_idx) in &leg2_route_to_unique {
        if leg2_rep_route[l2_u_idx].is_none() {
            leg2_rep_route[l2_u_idx] = Some(route_idx);
        }
    }
    for (u_idx, res) in leg2_res.iter().enumerate() {
        let out_opt = if res.success {
            leg2_rep_route[u_idx]
                .and_then(|r_idx| routes[r_idx].leg2.decode_amount_out(&res.returnData))
        } else {
            None
        };
        if out_opt.is_some() {
            leg2_calls_ok += 1;
        }
        decoded_unique_leg2.push(out_opt);
    }

    let mut usable_routes = 0_usize;
    // Deduplicate to only the single highest-gain (route, loan_size) per pair per block
    let mut best_per_pair: HashMap<Address, (u128, ArbitrageSignal)> = HashMap::new();

    for &(route_idx, l2_u_idx) in &leg2_route_to_unique {
        let Some(final_out) = decoded_unique_leg2.get(l2_u_idx).copied().flatten() else {
            continue;
        };
        let rt = &routes[route_idx];
        usable_routes += 1;
        let final_wei: u128 = final_out.try_into().unwrap_or(u128::MAX);
        let spread_bps = ((final_wei as f64 - rt.loan_wei as f64) / rt.loan_wei as f64) * 10_000.0;

        if spread_bps > best_spread_bps {
            best_spread_bps = spread_bps;
            best_label = rt.label.clone();
        }

        if final_wei > rt.loan_wei {
            let gain = final_wei - rt.loan_wei;
            let key = rt.pair.quote_token;
            let replace = best_per_pair
                .get(&key)
                .map(|(best_gain, _)| gain > *best_gain)
                .unwrap_or(true);
            if replace {
                let signal = ArbitrageSignal {
                    block_number,
                    pair: rt.pair.clone(),
                    leg1: rt.leg1.to_spec(),
                    leg2: rt.leg2.to_spec(),
                    direction_label: rt.dir_label,
                    candidate_loan_wei: rt.loan_wei,
                    expected_final_wei: final_wei,
                    detected_at: Instant::now(),
                    ws_rx_to_consume_us,
                    consume_to_scan_start_us,
                    rpc_quote_us,
                    rate_limit_sleep_us,
                    route_compute_us: 0,
                    prefilter_us: 0,
                    ingest_to_candidate_us: None,
                    is_recovery,
                };
                best_per_pair.insert(key, (gain, signal));
            }
        }
    }
    let route_compute_us =
        cpu_leg1_us.saturating_add(cpu_leg2_started.elapsed().as_micros() as u64);

    let prefilter_started = Instant::now();
    let raw_candidates = best_per_pair.len();
    let mut signals = Vec::with_capacity(raw_candidates);
    let eth_rate_opt = if cfg.eth_inr_rate > 0.0 {
        Some(cfg.eth_inr_rate)
    } else {
        None
    };
    for (_, (_, mut sig)) in best_per_pair {
        let single_pre_started = Instant::now();
        let dec = evaluate_cheap_prefilter(
            sig.candidate_loan_wei,
            sig.expected_final_wei,
            cfg.min_net_profit_inr,
            eth_rate_opt,
            PREFILTER_MIN_GAS_UNITS_FLOOR,
            PREFILTER_MIN_GAS_PRICE_WEI_FLOOR,
        );
        let single_pre_us = single_pre_started.elapsed().as_micros() as u64;
        if dec.passed {
            let ready_at = Instant::now();
            sig.detected_at = ready_at;
            sig.route_compute_us = route_compute_us;
            sig.prefilter_us = single_pre_us;
            sig.ingest_to_candidate_us = ws_received_at
                .map(|ws_rx| ready_at.saturating_duration_since(ws_rx).as_micros() as u64);
            signals.push(sig);
        } else {
            emit_telemetry(
                telemetry,
                PipelineTelemetryEvent::SignalFilteredOut {
                    block_number,
                    symbol: sig.pair.symbol,
                    direction_label: sig.direction_label,
                    base_token: sig.pair.base_token,
                    quote_token: sig.pair.quote_token,
                    leg1: sig.leg1,
                    leg2: sig.leg2,
                    loan_wei: sig.candidate_loan_wei,
                    expected_final_wei: sig.expected_final_wei,
                    reason: dec.reason,
                    gross_wei: dec.gross_wei,
                    min_cost_floor_wei: dec.min_cost_floor_wei,
                    prefilter_us: single_pre_us,
                },
            );
        }
    }
    let total_prefilter_us = prefilter_started.elapsed().as_micros() as u64;

    let final_spread = if best_spread_bps.is_finite() {
        best_spread_bps
    } else {
        0.0
    };
    emit_telemetry(
        telemetry,
        PipelineTelemetryEvent::BlockScanned {
            block_number,
            pairs: watchlist.len(),
            is_recovery,
            scan_mode,
            ws_rx_to_consume_us,
            consume_to_scan_start_us,
            rpc_quote_us,
            rate_limit_sleep_us,
            semaphore_wait_us,
            leg1_batch_wall_us: leg1_stats.batch_wall_us,
            leg2_batch_wall_us: leg2_stats.batch_wall_us,
            total_scan_wall_us: scan_started.elapsed().as_micros() as u64,
            rpc_request_count,
            rpc_request_start_interval_us,
            route_compute_us,
            prefilter_us: total_prefilter_us,
            leg1_calls_total,
            leg1_calls_ok,
            leg2_calls_raw,
            leg2_calls_total,
            leg2_calls_ok,
            usable_routes,
            raw_candidates,
            prefiltered_candidates: signals.len(),
            best_spread_bps: final_spread,
        },
    );

    Ok((block_number, final_spread, best_label, signals))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_leg_quoter_to_spec_preserves_metadata() {
        let q = Address::repeat_byte(0x11);
        let r = Address::repeat_byte(0x22);
        let f = Address::repeat_byte(0x33);

        let v3 = LegQuoter::V3 {
            quoter: q,
            router: r,
            fee: 500,
        };
        let spec_v3 = v3.to_spec();
        assert_eq!(spec_v3.kind, DexKind::UniswapV3);
        assert_eq!(spec_v3.router, r);
        assert_eq!(spec_v3.fee_or_tick_spacing, 500);

        let aero = LegQuoter::AeroV2 {
            router: r,
            factory: f,
            stable: true,
        };
        let spec_aero = aero.to_spec();
        assert_eq!(spec_aero.kind, DexKind::AerodromeV2);
        assert_eq!(spec_aero.factory, f);
        assert!(spec_aero.stable);

        let acl = LegQuoter::AeroCl {
            quoter: q,
            router: r,
            tick_spacing: 100,
        };
        let spec_acl = acl.to_spec();
        assert_eq!(spec_acl.kind, DexKind::AerodromeCL);
        assert_eq!(spec_acl.fee_or_tick_spacing, 100);
    }

    #[test]
    fn test_v3_and_v2_return_decoding() {
        let v3_leg = LegQuoter::V3 {
            quoter: Address::ZERO,
            router: Address::ZERO,
            fee: 100,
        };
        let encoded_v3 = IQuoterV2::quoteExactInputSingleCall::abi_encode_returns(&(
            U256::from(123_456_u64),
            alloy::primitives::aliases::U160::ZERO,
            0_u32,
            U256::ZERO,
        ));
        assert_eq!(
            v3_leg.decode_amount_out(&Bytes::from(encoded_v3)),
            Some(U256::from(123_456_u64))
        );

        let v2_leg = LegQuoter::V2 {
            router: Address::ZERO,
        };
        let encoded_v2 = IUniswapV2Router::getAmountsOutCall::abi_encode_returns(&(vec![
            U256::from(100_u64),
            U256::from(999_u64),
        ],));
        assert_eq!(
            v2_leg.decode_amount_out(&Bytes::from(encoded_v2)),
            Some(U256::from(999_u64))
        );
    }

    #[test]
    fn test_cheap_prefilter_boundaries_and_missing_optional_inputs() {
        // 1. Zero or negative gross spread -> rejected with ZERO_OR_NEGATIVE_GROSS
        let d0 = evaluate_cheap_prefilter(
            1_000_000,
            1_000_000,
            0.5,
            Some(200_000.0),
            100_000,
            1_000_000,
        );
        assert!(!d0.passed);
        assert_eq!(d0.reason, "ZERO_OR_NEGATIVE_GROSS");

        // 2. Tiny 10_000 wei gain below lower-bound floor -> BELOW_LOWER_BOUND_FLOOR
        let d1 = evaluate_cheap_prefilter(
            1_000_000_000_000_000_000,
            1_000_000_000_000_010_000,
            0.5,
            Some(200_000.0),
            100_000,
            1_000_000,
        );
        assert!(!d1.passed);
        assert_eq!(d1.reason, "BELOW_LOWER_BOUND_FLOOR");
        assert!(d1.min_cost_floor_wei > 10_000);

        // 3. Missing optional eth_inr_rate (None) -> never rejects on INR floor; only checks L2 lower bound
        let d2 = evaluate_cheap_prefilter(
            1_000_000_000_000_000_000,
            1_000_000_200_000_000_000, // 200e9 wei > 100k * 1_000_000 = 100e9 wei
            100.0,
            None,
            100_000,
            1_000_000,
        );
        assert!(d2.passed);
        assert_eq!(d2.reason, "PASSED");

        // 4. Boundary viable candidate -> passes cheap filter to reach full simulator
        let d3 = evaluate_cheap_prefilter(
            1_000_000_000_000_000_000,
            1_010_000_000_000_000_000,
            0.5,
            Some(200_000.0),
            100_000,
            1_000_000,
        );
        assert!(d3.passed);
        assert_eq!(d3.reason, "PASSED");
    }

    #[test]
    fn test_block_delivery_tracker_ordering_gaps_and_bounded_recovery() {
        let mut tracker = BlockDeliveryTracker::default();
        assert_eq!(tracker.on_header(100), BlockDeliveryAction::ProcessRealtime);
        assert_eq!(tracker.on_header(101), BlockDeliveryAction::ProcessRealtime);
        assert_eq!(tracker.on_header(101), BlockDeliveryAction::IgnoreDuplicate);
        assert_eq!(
            tracker.on_header(99),
            BlockDeliveryAction::ProcessOutOfOrder
        );

        // Small gap (101 -> 104): recovers 102, 103 with 0 unrecovered
        assert_eq!(
            tracker.on_header(104),
            BlockDeliveryAction::RecoverAndProcess {
                missed_blocks: vec![102, 103],
                unrecovered_count: 0,
            }
        );

        // Large gap (104 -> 110, missing 5 blocks): recovers bounded last 3 (107,108,109), 2 unrecovered
        assert_eq!(
            tracker.on_header(110),
            BlockDeliveryAction::RecoverAndProcess {
                missed_blocks: vec![107, 108, 109],
                unrecovered_count: 2,
            }
        );
        assert_eq!(tracker.duplicates, 1);
        assert_eq!(tracker.out_of_order, 1);
        assert_eq!(tracker.gaps, 2);
        assert_eq!(tracker.missing_blocks_total, 7);
        assert_eq!(tracker.unrecovered_blocks_total, 2);
        // Recovery successes remain 0 until actual recovery scans succeed; last_seen_block stays monotonic (110)
        assert_eq!(tracker.recovery_attempts, 0);
        assert_eq!(tracker.recovery_successes, 0);
        assert_eq!(tracker.last_seen_block, Some(110));

        // Out-of-order header must NEVER move last_seen_block backwards
        assert_eq!(
            tracker.on_header(105),
            BlockDeliveryAction::ProcessOutOfOrder
        );
        assert_eq!(tracker.last_seen_block, Some(110));
        assert_eq!(tracker.out_of_order, 2);
    }

    #[tokio::test]
    async fn test_recovery_retries_failures_and_exact_block_id() {
        // 1. Failed recovery does not increment recovery_successes, retains error, and emits RECOVERY_FAILED
        let mut fail_tracker = BlockDeliveryTracker::default();
        let (telem_tx, mut telem_rx) = mpsc::channel::<PipelineTelemetryEvent>(16);
        let counters = Arc::new(TelemetryCounters::default());
        let sink: TelemetrySink = (telem_tx, counters);

        let mut seen_block_ids = Vec::new();
        recover_missed_blocks_with(&mut fail_tracker, &[500], Some(&sink), |blk, bid| {
            seen_block_ids.push((blk, bid));
            async move { Err(anyhow::anyhow!("RPC timeout on block {blk}")) }
        })
        .await;

        assert_eq!(seen_block_ids, vec![(500, BlockId::number(500)); 3]);
        assert_eq!(fail_tracker.recovery_attempts, 3);
        assert_eq!(fail_tracker.recovery_successes, 0);
        assert_eq!(fail_tracker.recovery_failures, 1);
        assert_eq!(fail_tracker.unrecovered_blocks_total, 1);
        assert_eq!(fail_tracker.failed_recovery_blocks.len(), 1);
        assert_eq!(fail_tracker.failed_recovery_blocks[0].block_number, 500);
        assert!(fail_tracker.failed_recovery_blocks[0]
            .error
            .contains("RPC timeout"));

        let mut saw_recovery_failed = false;
        let mut retry_events = 0_u32;
        while let Ok(ev) = telem_rx.try_recv() {
            match ev {
                PipelineTelemetryEvent::RecoveryRetryAttemptFailed {
                    block_number,
                    failure_kind,
                    ..
                } => {
                    assert_eq!(block_number, 500);
                    assert_eq!(failure_kind, DataFailureKind::TransportError);
                    retry_events += 1;
                }
                PipelineTelemetryEvent::BlockDeliveryIssue {
                    kind,
                    block_number,
                    unrecovered_count,
                    ..
                } => {
                    assert_eq!(kind, "RECOVERY_FAILED");
                    assert_eq!(block_number, 500);
                    assert_eq!(unrecovered_count, 1);
                    saw_recovery_failed = true;
                }
                PipelineTelemetryEvent::RecoveryOutcome {
                    block_number,
                    succeeded,
                    failure_kind,
                    ..
                } => {
                    assert_eq!(block_number, 500);
                    assert!(!succeeded);
                    assert_eq!(failure_kind, Some(DataFailureKind::TransportError));
                }
                other => panic!("Unexpected telemetry event: {other:?}"),
            }
        }
        assert!(saw_recovery_failed);
        assert_eq!(retry_events, 3);

        // 2. Transient failure followed by successful retry increments recovery_successes exactly once
        let mut retry_tracker = BlockDeliveryTracker::default();
        let mut call_num = 0_u32;
        recover_missed_blocks_with(&mut retry_tracker, &[600], None, |_blk, bid| {
            assert_eq!(bid, BlockId::number(600));
            call_num += 1;
            let cur = call_num;
            async move {
                if cur == 1 {
                    Err(anyhow::anyhow!("transient 429"))
                } else {
                    Ok(())
                }
            }
        })
        .await;

        assert_eq!(retry_tracker.recovery_attempts, 2);
        assert_eq!(retry_tracker.recovery_successes, 1);
        assert_eq!(retry_tracker.recovery_failures, 0);
        assert_eq!(retry_tracker.unrecovered_blocks_total, 0);
        assert!(retry_tracker.failed_recovery_blocks.is_empty());
    }

    #[test]
    fn test_coalesce_to_latest_header_drains_stale_headers() {
        let (tx, mut rx) = mpsc::channel::<BlockHeaderEvent>(8);
        let t0 = Instant::now();
        let first = BlockHeaderEvent {
            block_number: 100,
            provider_timestamp_secs: None,
            ws_received_at: t0,
        };
        tx.try_send(BlockHeaderEvent {
            block_number: 101,
            provider_timestamp_secs: None,
            ws_received_at: t0,
        })
        .unwrap();
        tx.try_send(BlockHeaderEvent {
            block_number: 102,
            provider_timestamp_secs: None,
            ws_received_at: t0,
        })
        .unwrap();
        tx.try_send(BlockHeaderEvent {
            block_number: 103,
            provider_timestamp_secs: None,
            ws_received_at: t0,
        })
        .unwrap();

        let (latest, skipped) = coalesce_to_latest_header(first, &mut rx);
        assert_eq!(latest.block_number, 103);
        assert_eq!(skipped, 3);
    }

    #[test]
    fn test_deduplicate_leg1_calls_preserves_exact_route_mapping() {
        let pair = WatchedPair {
            symbol: "CFG_0".to_string(),
            base_token: Address::repeat_byte(0x01),
            quote_token: Address::repeat_byte(0x02),
            router_a: Address::repeat_byte(0x03),
            router_b: Address::repeat_byte(0x04),
        };
        let q = Address::repeat_byte(0x05);
        let r = Address::repeat_byte(0x06);
        let leg1_acl_1 = LegQuoter::AeroCl {
            quoter: q,
            router: r,
            tick_spacing: 1,
        };
        let leg1_acl_50 = LegQuoter::AeroCl {
            quoter: q,
            router: r,
            tick_spacing: 50,
        };
        let leg2_v3_100 = LegQuoter::V3 {
            quoter: q,
            router: r,
            fee: 100,
        };
        let leg2_v3_500 = LegQuoter::V3 {
            quoter: q,
            router: r,
            fee: 500,
        };

        // 4 routes: first two share identical Leg 1 (AeroCL ts=1, loan=1e18),
        // third has different tick_spacing (50), fourth has different loan (2e18).
        let routes = vec![
            CandidateRoute {
                pair: pair.clone(),
                leg1: leg1_acl_1,
                leg2: leg2_v3_100,
                label: "r0".to_string(),
                dir_label: "AeroCL->V3",
                loan_wei: 1_000_000_000_000_000_000,
            },
            CandidateRoute {
                pair: pair.clone(),
                leg1: leg1_acl_1,
                leg2: leg2_v3_500,
                label: "r1".to_string(),
                dir_label: "AeroCL->V3",
                loan_wei: 1_000_000_000_000_000_000,
            },
            CandidateRoute {
                pair: pair.clone(),
                leg1: leg1_acl_50,
                leg2: leg2_v3_100,
                label: "r2".to_string(),
                dir_label: "AeroCL->V3",
                loan_wei: 1_000_000_000_000_000_000,
            },
            CandidateRoute {
                pair,
                leg1: leg1_acl_1,
                leg2: leg2_v3_100,
                label: "r3".to_string(),
                dir_label: "AeroCL->V3",
                loan_wei: 2_000_000_000_000_000_000,
            },
        ];

        let (unique_calls, mapping) = deduplicate_leg1_calls(&routes);
        assert_eq!(unique_calls.len(), 3);
        assert_eq!(mapping, vec![0, 0, 1, 2]);
        for (idx, rt) in routes.iter().enumerate() {
            let expected = rt.leg1.encode_quote(
                rt.pair.base_token,
                rt.pair.quote_token,
                U256::from(rt.loan_wei),
            );
            let actual = &unique_calls[mapping[idx]];
            assert_eq!((actual.0, actual.1.clone()), expected);
        }
    }

    #[tokio::test]
    async fn test_recovery_coordinator_outcomes_and_deduplication() {
        let coord = RecoveryCoordinator::new(3);
        let (tx, mut rx) = mpsc::channel::<u64>(8);

        // 1. All recovery attempts fail -> block is NOT marked scanned, remains eligible
        assert!(coord.try_enqueue(100, &tx, None).await);
        assert_eq!(rx.recv().await.unwrap(), 100);
        assert!(coord.try_start_work(100, None).await);
        // Duplicate enqueue while in-flight is rejected
        assert!(!coord.try_enqueue(100, &tx, None).await);
        coord.finish_work(100, false, None).await;
        // Because it failed, it can be retried later and eventually succeed
        assert!(coord.try_enqueue(100, &tx, None).await);
        assert_eq!(rx.recv().await.unwrap(), 100);
        assert!(coord.try_start_work(100, None).await);
        coord.finish_work(100, true, None).await;
        // Now scanned -> duplicate enqueue rejected
        assert!(!coord.try_enqueue(100, &tx, None).await);

        // 2. Duplicate enqueue while pending -> only one active operation
        assert!(coord.try_enqueue(300, &tx, None).await);
        assert!(!coord.try_enqueue(300, &tx, None).await);
        assert_eq!(rx.recv().await.unwrap(), 300);

        // 3. Realtime scan succeeds while 200 is pending -> recovery skips duplicate scan
        assert!(coord.try_enqueue(200, &tx, None).await);
        assert_eq!(rx.recv().await.unwrap(), 200);
        coord.mark_realtime_scanned(200).await;
        assert!(!coord.try_start_work(200, None).await);

        // 4. Bounded retention (max_scanned_retain=3): 100, 200, 400, 500 -> retains 3 newest
        coord.mark_realtime_scanned(400).await;
        coord.mark_realtime_scanned(500).await;
        let st = coord.state.lock().await;
        assert_eq!(st.scanned.len(), 3);
        assert!(!st.scanned.contains(&100));
        assert!(st.scanned.contains(&500));
    }

    #[tokio::test]
    async fn test_recovery_coordinator_realtime_while_in_flight() {
        // Documents intended behavior: we do NOT cancel an already in-flight RPC when realtime
        // finishes the same block; both are exact-block pinned, and finish_work cleanly clears
        // in_flight while keeping the block in scanned without state corruption.
        let coord = RecoveryCoordinator::new(16);
        let (tx, mut rx) = mpsc::channel::<u64>(8);

        assert!(coord.try_enqueue(777, &tx, None).await);
        assert_eq!(rx.recv().await.unwrap(), 777);
        assert!(coord.try_start_work(777, None).await);

        // Realtime completes block 777 while recovery is already in flight
        coord.mark_realtime_scanned(777).await;
        {
            let st = coord.state.lock().await;
            assert!(st.in_flight.contains(&777));
            assert!(st.scanned.contains(&777));
        }

        // In-flight recovery finishes (whether ok or err) -> in_flight cleared, scanned preserved
        coord.finish_work(777, false, None).await;
        let st = coord.state.lock().await;
        assert!(!st.in_flight.contains(&777));
        assert!(st.scanned.contains(&777));
    }

    #[tokio::test]
    async fn test_global_rpc_scheduler_shared_concurrency_and_pacing() {
        let counters = Arc::new(TelemetryCounters::default());
        let scheduler = Arc::new(GlobalRpcScheduler::new(2, 40, Some(Arc::clone(&counters))));
        let in_flight = Arc::new(AtomicU64::new(0));
        let max_seen = Arc::new(AtomicU64::new(0));
        let intervals = Arc::new(Mutex::new(Vec::new()));

        // Simulate 2 realtime requests (one slow/blocked holding 1 permit, one normal)
        // plus 2 recovery requests (including a retry) sharing the same scheduler.
        let mut handles = Vec::new();
        for task_idx in 0..4 {
            let sched = Arc::clone(&scheduler);
            let in_flight = Arc::clone(&in_flight);
            let max_seen = Arc::clone(&max_seen);
            let intervals = Arc::clone(&intervals);
            handles.push(tokio::spawn(async move {
                let attempts = if task_idx == 3 { 2 } else { 1 };
                let priority = if task_idx < 2 {
                    RpcPriority::Realtime
                } else {
                    RpcPriority::Recovery
                };
                for _ in 0..attempts {
                    let (permit, _sleep_us, _sem_wait_us, iv) =
                        sched.acquire_rpc_slot(priority).await;
                    if let Some(iv_us) = iv {
                        intervals.lock().await.push(iv_us);
                    }
                    let cur = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    max_seen.fetch_max(cur, Ordering::SeqCst);
                    let hold_ms = if task_idx == 0 { 90 } else { 15 };
                    sleep(Duration::from_millis(hold_ms)).await;
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    drop(permit);
                }
            }));
        }
        for h in handles {
            h.await.unwrap();
        }

        // Combined in-flight across realtime + recovery never exceeded 2
        assert!(max_seen.load(Ordering::SeqCst) <= 2);
        // 5 total RPC starts (4 initial + 1 retry) -> 4 actual start intervals >= 30ms
        let ivs = intervals.lock().await;
        assert_eq!(ivs.len(), 4);
        assert_eq!(counters.rt_rpc_starts.load(Ordering::Relaxed), 2);
        assert_eq!(counters.rec_rpc_starts.load(Ordering::Relaxed), 3);
        for &iv_us in ivs.iter() {
            assert!(
                iv_us >= 30_000,
                "expected global actual start spacing >= 30ms, got {}us",
                iv_us
            );
        }
    }

    #[tokio::test]
    async fn test_global_rpc_scheduler_prioritizes_realtime_over_recovery() {
        let scheduler = Arc::new(GlobalRpcScheduler::new(4, 10, None));
        // Hold 1 recovery slot (max_rec_concurrent = 1)
        let (rec_permit, _, _, _) = scheduler.acquire_rpc_slot(RpcPriority::Recovery).await;

        // Second recovery task must wait while rec_in_flight == 1;
        // a realtime task spawned afterward must complete BEFORE the second recovery task acquires.
        let order = Arc::new(Mutex::new(Vec::new()));
        let sched_rec2 = Arc::clone(&scheduler);
        let ord_rec2 = Arc::clone(&order);
        let rec2_handle = tokio::spawn(async move {
            let (p, _, _, _) = sched_rec2.acquire_rpc_slot(RpcPriority::Recovery).await;
            ord_rec2.lock().await.push("recovery2");
            drop(p);
        });

        sleep(Duration::from_millis(20)).await;
        let sched_rt = Arc::clone(&scheduler);
        let ord_rt = Arc::clone(&order);
        let rt_handle = tokio::spawn(async move {
            let (p, _, _, _) = sched_rt.acquire_rpc_slot(RpcPriority::Realtime).await;
            ord_rt.lock().await.push("realtime");
            drop(p);
        });

        rt_handle.await.unwrap();
        drop(rec_permit);
        rec2_handle.await.unwrap();

        let ord = order.lock().await;
        assert_eq!(*ord, vec!["realtime", "recovery2"]);
    }

    #[test]
    fn test_deduplicate_leg2_calls_and_skip_zero_router() {
        let cfg = SystemConfig {
            rpc_url: String::new(),
            ws_url: None,
            private_key: String::new(),
            contract_address: String::new(),
            balancer_vault: String::new(),
            multicall3: String::new(),
            gas_price_oracle: String::new(),
            uniswap_v3_quoter: Some(format!("{:#x}", Address::repeat_byte(0x11))),
            uniswap_v3_router: Some(format!("{:#x}", Address::repeat_byte(0x12))),
            aerodrome_router: None,
            aerodrome_factory: None,
            aero_cl_quoter: None,
            aero_cl_router: None,
            enable_factory_scan: false,
            router_a: String::new(),
            router_b: String::new(),
            factory_a: String::new(),
            factory_b: String::new(),
            weth_address: String::new(),
            target_tokens: vec![],
            loan_sizes_wei: vec![1_000_000_000_000_000_000],
            flash_loan_fee_bps: 0,
            dex_fee_bps: 60,
            poll_interval_ms: 3000,
            multicall_pace_ms: 120,
            multicall_max_concurrent: 4,
            eth_inr_rate: 300_000.0,
            usd_inr_rate: 85.0,
            chainlink_eth_usd: None,
            min_net_profit_inr: 1.0,
            max_gas_gwei: 0.5,
            max_daily_reverts: 3,
            max_signal_age_blocks: 2,
            prior_win_rate: 0.05,
            scale_out_target_inr: 1500.0,
            tax_db_path: String::new(),
            tax_csv_path: String::new(),
            acquisition_from_block: None,
            acquisition_to_block: None,
            acquisition_dataset_kind: "shadow_realtime_monitor".to_string(),
            dry_run: true,
            research_mode: true,
        };

        let pair_zero_b = WatchedPair {
            symbol: "ZERO_B".to_string(),
            base_token: Address::repeat_byte(0x01),
            quote_token: Address::repeat_byte(0x02),
            router_a: Address::repeat_byte(0x03),
            router_b: Address::ZERO,
        };
        let routes = build_candidate_routes(&cfg, &[pair_zero_b]);
        // Only V2A + V3 routes (no V2B / 0x000... routes) -> 3 fee tiers * 2 directions = 6 routes
        assert_eq!(routes.len(), 6);
        assert!(routes.iter().all(|r| !r.label.contains("V2B")));

        // Verify Leg 2 deduplication collapses identical (target, call_data) across routes
        let (_u1, r_to_l1) = deduplicate_leg1_calls(&routes);
        let mut decoded_leg1 = vec![None; _u1.len()];
        // Give two distinct routes the same mid_out -> identical Leg 2 V2A call if leg2 == V2A
        for (i, rt) in routes.iter().enumerate() {
            if matches!(rt.leg2, LegQuoter::V2 { .. }) {
                decoded_leg1[r_to_l1[i]] = Some(U256::from(500_u64));
            }
        }
        let (l2_calls, l2_map) = deduplicate_leg2_calls(&routes, &r_to_l1, &decoded_leg1);
        assert_eq!(l2_map.len(), 3); // 3 V3->V2A routes
        assert_eq!(l2_calls.len(), 1); // All 3 share identical V2A(mid_out=500) call
    }

    #[tokio::test]
    async fn test_slow_recovery_worker_does_not_block_realtime_queue() {
        let (rec_tx, mut rec_rx) = mpsc::channel::<u64>(2);
        let (rt_tx, mut rt_rx) = mpsc::channel::<u64>(8);

        // Slow recovery consumer (sleeps 200ms per item)
        let rec_worker = tokio::spawn(async move {
            while let Some(_blk) = rec_rx.recv().await {
                sleep(Duration::from_millis(200)).await;
            }
        });

        // Bounded recovery queue saturates without blocking realtime sends
        assert!(rec_tx.try_send(101).is_ok());
        assert!(rec_tx.try_send(102).is_ok());
        // 3rd may drop if queue is full, never blocking realtime path
        let _ = rec_tx.try_send(103);

        let t0 = Instant::now();
        rt_tx.try_send(200).unwrap();
        let got = rt_rx.recv().await.unwrap();
        assert_eq!(got, 200);
        assert!(t0.elapsed() < Duration::from_millis(50));

        rec_worker.abort();
    }

    #[tokio::test]
    async fn test_global_rpc_scheduler_sustained_realtime_and_bounded_recovery() {
        let scheduler = Arc::new(GlobalRpcScheduler::new(4, 15, None));
        let rt_done = Arc::new(AtomicU64::new(0));
        let rec_done = Arc::new(AtomicU64::new(0));

        // Sustained realtime bursts (6 requests) alongside 3 recovery requests
        let sched_rt = Arc::clone(&scheduler);
        let rt_cnt = Arc::clone(&rt_done);
        let rt_task = tokio::spawn(async move {
            for _ in 0..6 {
                let (p, _, _, _) = sched_rt.acquire_rpc_slot(RpcPriority::Realtime).await;
                sleep(Duration::from_millis(10)).await;
                rt_cnt.fetch_add(1, Ordering::SeqCst);
                drop(p);
            }
        });

        let sched_rec = Arc::clone(&scheduler);
        let rec_cnt = Arc::clone(&rec_done);
        let rec_task = tokio::spawn(async move {
            for _ in 0..3 {
                let (p, _, _, _) = sched_rec.acquire_rpc_slot(RpcPriority::Recovery).await;
                sleep(Duration::from_millis(10)).await;
                rec_cnt.fetch_add(1, Ordering::SeqCst);
                drop(p);
            }
        });

        rt_task.await.unwrap();
        rec_task.await.unwrap();
        assert_eq!(rt_done.load(Ordering::SeqCst), 6);
        assert_eq!(rec_done.load(Ordering::SeqCst), 3);
        assert_eq!(scheduler.rt_waiting.load(Ordering::SeqCst), 0);
        assert_eq!(scheduler.rt_in_flight.load(Ordering::SeqCst), 0);
        assert_eq!(scheduler.rec_in_flight.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn test_global_rpc_scheduler_cancellation_safety() {
        let scheduler = Arc::new(GlobalRpcScheduler::new(1, 20, None));
        // Hold the single permit
        let (held, _, _, _) = scheduler.acquire_rpc_slot(RpcPriority::Realtime).await;

        // Spawn a waiting realtime task and a waiting recovery task, then abort both mid-wait
        let s1 = Arc::clone(&scheduler);
        let h_rt = tokio::spawn(async move {
            let _ = s1.acquire_rpc_slot(RpcPriority::Realtime).await;
        });
        let s2 = Arc::clone(&scheduler);
        let h_rec = tokio::spawn(async move {
            let _ = s2.acquire_rpc_slot(RpcPriority::Recovery).await;
        });

        sleep(Duration::from_millis(20)).await;
        h_rt.abort();
        h_rec.abort();
        let _ = h_rt.await;
        let _ = h_rec.await;
        drop(held);

        // Counters and semaphore permits must be completely clean after cancellation
        assert_eq!(scheduler.rt_waiting.load(Ordering::SeqCst), 0);
        assert_eq!(scheduler.rt_in_flight.load(Ordering::SeqCst), 0);
        assert_eq!(scheduler.rec_in_flight.load(Ordering::SeqCst), 0);
        let (p_next, _, _, _) = scheduler.acquire_rpc_slot(RpcPriority::Realtime).await;
        drop(p_next);
    }

    #[tokio::test]
    async fn test_resumable_acquisition_interruption_restart_and_resume() {
        let mut p = std::env::temp_dir();
        p.push(format!("cryp_resumable_int_{}.db", std::process::id()));
        let db = p.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&db);

        // Run 1: acquires 100, 101, 102 then interrupts via shutdown_rx before 103..=105
        {
            let cp = CheckpointPersistenceWorker::spawn(&db, 16).unwrap();
            let cp_handle = cp.handle().unwrap();
            let (sh_tx, mut sh_rx) = watch::channel(false);
            let mut seen_run1 = Vec::new();
            let count = run_resumable_acquisition_range(
                &db,
                &cp_handle,
                8453,
                "resumable_test",
                100,
                105,
                &mut sh_rx,
                None,
                |blk| {
                    seen_run1.push(blk);
                    if blk == 102 {
                        let _ = sh_tx.send(true);
                    }
                    async move { Ok(()) }
                },
            )
            .await
            .unwrap();
            assert_eq!(count, 3);
            assert_eq!(seen_run1, vec![100, 101, 102]);
            drop(cp_handle);
            let st = cp.shutdown_and_drain().unwrap();
            assert_eq!(st.persisted_blocks, 3);
            assert_eq!(st.last_contiguous_block, Some(102));
        }

        // Run 2 (restart): resumes at 103, finishes 103..=105, never re-fetches 100..=102
        {
            let cp = CheckpointPersistenceWorker::spawn(&db, 16).unwrap();
            let cp_handle = cp.handle().unwrap();
            let (_sh_tx, mut sh_rx) = watch::channel(false);
            let mut seen_run2 = Vec::new();
            let count = run_resumable_acquisition_range(
                &db,
                &cp_handle,
                8453,
                "resumable_test",
                100,
                105,
                &mut sh_rx,
                None,
                |blk| {
                    seen_run2.push(blk);
                    async move { Ok(()) }
                },
            )
            .await
            .unwrap();
            assert_eq!(count, 3);
            assert_eq!(seen_run2, vec![103, 104, 105]);
            drop(cp_handle);
            let st = cp.shutdown_and_drain().unwrap();
            assert_eq!(st.last_contiguous_block, Some(105));
            let store = DataCompletenessStore::new(&db).unwrap();
            assert_eq!(
                store
                    .next_resume_block(8453, "resumable_test", 100, 105)
                    .unwrap(),
                None
            );
        }

        let _ = std::fs::remove_file(&db);
    }

    #[tokio::test]
    async fn test_resumable_acquisition_failure_never_skips_gap_and_classifies_errors() {
        let mut p = std::env::temp_dir();
        p.push(format!("cryp_resumable_err_{}.db", std::process::id()));
        let db = p.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&db);

        let cp = CheckpointPersistenceWorker::spawn(&db, 16).unwrap();
        let cp_handle = cp.handle().unwrap();
        let (_sh_tx, mut sh_rx) = watch::channel(false);
        let (telem_tx, mut telem_rx) = mpsc::channel(32);
        let sink: TelemetrySink = (telem_tx, Arc::new(TelemetryCounters::default()));

        let count = run_resumable_acquisition_range(
            &db,
            &cp_handle,
            8453,
            "err_test",
            100,
            105,
            &mut sh_rx,
            Some(&sink),
            |blk| async move {
                match blk {
                    102 => Err(anyhow::anyhow!("missing trie node at block 102")),
                    103 => Err(anyhow::anyhow!("opaque provider anomaly xyz")),
                    _ => Ok(()),
                }
            },
        )
        .await
        .unwrap();

        assert_eq!(count, 4); // 100, 101, 104, 105
        drop(cp_handle);
        let st = cp.shutdown_and_drain().unwrap();
        // Out-of-order 104, 105 must NOT advance contiguous cursor past failed 102
        assert_eq!(st.last_contiguous_block, Some(101));

        let store = DataCompletenessStore::new(&db).unwrap();
        assert_eq!(
            store.next_resume_block(8453, "err_test", 100, 105).unwrap(),
            Some(102)
        );

        let mut failed_events = Vec::new();
        while let Ok(ev) = telem_rx.try_recv() {
            if let PipelineTelemetryEvent::BlockScanFailed {
                block_number,
                failure_kind,
                ..
            } = ev
            {
                failed_events.push((block_number, failure_kind));
            }
        }
        assert_eq!(
            failed_events,
            vec![
                (102, DataFailureKind::ArchiveUnavailable),
                (103, DataFailureKind::UnknownRpcError),
            ]
        );

        let _ = std::fs::remove_file(&db);
    }

    #[tokio::test]
    async fn test_recovery_retries_classify_error_and_succeed_after_earlier_failure() {
        let (telem_tx, mut telem_rx) = mpsc::channel(32);
        let sink: TelemetrySink = (telem_tx, Arc::new(TelemetryCounters::default()));
        let mut tracker = BlockDeliveryTracker::default();

        // Block 700 fails once with 429, then succeeds on retry
        let mut attempts_700 = 0_u32;
        let out_ok = recover_missed_blocks_with(&mut tracker, &[700], Some(&sink), |_blk, _bid| {
            attempts_700 += 1;
            let cur = attempts_700;
            async move {
                if cur == 1 {
                    Err(anyhow::anyhow!("HTTP 429 Too Many Requests"))
                } else {
                    Ok(())
                }
            }
        })
        .await;
        assert_eq!(out_ok, vec![(700, true)]);

        // Block 701 exhausts retries with pruned state error -> classified as StatePruned
        let out_fail =
            recover_missed_blocks_with(&mut tracker, &[701], Some(&sink), |_blk, _bid| async {
                Err(anyhow::anyhow!("distance to target block exceeds maximum"))
            })
            .await;
        assert_eq!(out_fail, vec![(701, false)]);

        let mut outcomes = Vec::new();
        while let Ok(ev) = telem_rx.try_recv() {
            if let PipelineTelemetryEvent::RecoveryOutcome {
                block_number,
                succeeded,
                failure_kind,
                ..
            } = ev
            {
                outcomes.push((block_number, succeeded, failure_kind));
            }
        }
        assert_eq!(
            outcomes,
            vec![
                (700, true, None),
                (701, false, Some(DataFailureKind::StatePruned)),
            ]
        );
    }

    #[tokio::test]
    async fn test_live_stream_baseline_restart_and_downtime_backfill() {
        let mut p = std::env::temp_dir();
        p.push(format!("cryp_live_backfill_{}.db", std::process::id()));
        let db = p.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&db);

        // Session 1: no prior live checkpoint -> establishes baseline at head=1000 (never claims <1000)
        {
            let cp = CheckpointPersistenceWorker::spawn(&db, 16).unwrap();
            let cp_handle = cp.handle().unwrap();
            let (_sh_tx, mut sh_rx) = watch::channel(false);
            let mut seen = Vec::new();
            let res = prepare_and_backfill_live_stream(
                &db,
                &cp_handle,
                8453,
                "live_ws_stream",
                1000,
                &mut sh_rx,
                None,
                |blk| {
                    seen.push(blk);
                    async move { Ok(()) }
                },
            )
            .await
            .unwrap();
            assert_eq!(res.stream_start, 1000);
            assert_eq!(res.succeeded_blocks, vec![1000]);
            assert!(res.failed_blocks.is_empty());
            assert_eq!(seen, vec![1000]);

            // Simulate live block 1001 & 1002 completed directly via handle
            cp_handle
                .enqueue_block_completed(
                    8453,
                    "live_ws_stream",
                    res.stream_start,
                    OPEN_ENDED_RANGE_END,
                    1001,
                )
                .unwrap();
            cp_handle
                .enqueue_block_completed(
                    8453,
                    "live_ws_stream",
                    res.stream_start,
                    OPEN_ENDED_RANGE_END,
                    1002,
                )
                .unwrap();
            drop(cp_handle);
            let st = cp.shutdown_and_drain().unwrap();
            assert_eq!(st.last_contiguous_block, Some(1002));
        }

        // Session 2 (restart after downtime): head is now 1005 -> backfills 1003..=1005 under SAME stream_start=1000
        {
            let cp = CheckpointPersistenceWorker::spawn(&db, 16).unwrap();
            let cp_handle = cp.handle().unwrap();
            let (_sh_tx, mut sh_rx) = watch::channel(false);
            let mut seen_restart = Vec::new();
            let res = prepare_and_backfill_live_stream(
                &db,
                &cp_handle,
                8453,
                "live_ws_stream",
                1005,
                &mut sh_rx,
                None,
                |blk| {
                    seen_restart.push(blk);
                    async move { Ok(()) }
                },
            )
            .await
            .unwrap();
            assert_eq!(res.stream_start, 1000);
            assert_eq!(res.succeeded_blocks, vec![1003, 1004, 1005]);
            assert!(res.failed_blocks.is_empty());
            assert_eq!(seen_restart, vec![1003, 1004, 1005]);
            drop(cp_handle);
            let st = cp.shutdown_and_drain().unwrap();
            assert_eq!(st.last_contiguous_block, Some(1005));

            let store = DataCompletenessStore::new(&db).unwrap();
            assert_eq!(
                store
                    .latest_live_stream_checkpoint(8453, "live_ws_stream")
                    .unwrap(),
                Some((1000, OPEN_ENDED_RANGE_END, Some(1005)))
            );
        }

        let _ = std::fs::remove_file(&db);
    }

    #[tokio::test]
    async fn test_telemetry_channel_saturation_without_checkpoint_loss() {
        let mut p = std::env::temp_dir();
        p.push(format!("cryp_telem_sat_{}.db", std::process::id()));
        let db = p.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&db);

        // Deliberately tiny telemetry channel (cap=1) with NO consumer draining it -> saturated & dropping!
        let (telem_tx, _telem_rx_never_drained) = mpsc::channel(1);
        let counters = Arc::new(TelemetryCounters::default());
        let sink: TelemetrySink = (telem_tx, Arc::clone(&counters));
        for i in 0..5 {
            emit_telemetry(
                Some(&sink),
                PipelineTelemetryEvent::HeadersCoalesced {
                    skipped_count: 1,
                    latest_block_number: 500 + i,
                },
            );
        }
        assert!(counters.dropped.load(Ordering::Relaxed) >= 4);

        let cp = CheckpointPersistenceWorker::spawn(&db, 4).unwrap();
        let cp_handle = cp.handle().unwrap();
        let (_sh_tx, mut sh_rx) = watch::channel(false);

        let count = run_resumable_acquisition_range(
            &db,
            &cp_handle,
            8453,
            "sat_test",
            500,
            509,
            &mut sh_rx,
            Some(&sink),
            |_blk| async move { Ok(()) },
        )
        .await
        .unwrap();
        assert_eq!(count, 10);
        drop(cp_handle);
        let st = cp.shutdown_and_drain().unwrap();
        assert_eq!(st.persisted_blocks, 10);
        assert_eq!(st.last_contiguous_block, Some(509));

        let store = DataCompletenessStore::new(&db).unwrap();
        assert_eq!(
            store.next_resume_block(8453, "sat_test", 500, 509).unwrap(),
            None
        );

        let _ = std::fs::remove_file(&db);
    }

    #[tokio::test]
    async fn test_checkpoint_persistence_failure_prevents_durable_completion() {
        let mut p = std::env::temp_dir();
        p.push(format!("cryp_cp_fail_{}.db", std::process::id()));
        let db = p.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&db);

        let cp = CheckpointPersistenceWorker::spawn(&db, 4).unwrap();
        let cp_handle = cp.handle().unwrap();
        let (_sh_tx, mut sh_rx) = watch::channel(false);
        let db_for_scan = db.clone();

        // Drop checkpoint table after startup resume query succeeds, simulating mid-run DB failure
        let scan_res = run_resumable_acquisition_range(
            &db,
            &cp_handle,
            8453,
            "fail_test",
            600,
            605,
            &mut sh_rx,
            None,
            |blk| {
                let db_path = db_for_scan.clone();
                async move {
                    if blk == 600 {
                        let store = DataCompletenessStore::new(&db_path).unwrap();
                        store.drop_completed_blocks_table_for_test().unwrap();
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    Ok(())
                }
            },
        )
        .await;
        drop(cp_handle);
        let drain_res = cp.shutdown_and_drain();
        assert!(scan_res.is_err() || drain_res.is_err());

        // Block 600 must NOT be marked durably complete
        let store = DataCompletenessStore::new(&db).unwrap();
        assert_eq!(
            store
                .next_resume_block(8453, "fail_test", 600, 605)
                .unwrap(),
            Some(600)
        );

        let _ = std::fs::remove_file(&db);
    }

    #[tokio::test]
    async fn test_recovery_preserves_all_failed_attempt_categories_on_success() {
        let (telem_tx, mut telem_rx) = mpsc::channel(32);
        let sink: TelemetrySink = (telem_tx, Arc::new(TelemetryCounters::default()));
        let mut tracker = BlockDeliveryTracker::default();

        // Attempt 1: RateLimited, Attempt 2: ArchiveUnavailable, Attempt 3: Ok (MAX_RECOVERY_RETRIES=2)
        let mut attempt = 0_u32;
        let out = recover_missed_blocks_with(&mut tracker, &[800], Some(&sink), |_blk, _bid| {
            attempt += 1;
            let cur = attempt;
            async move {
                match cur {
                    1 => Err(anyhow::anyhow!("429 Too Many Requests")),
                    2 => Err(anyhow::anyhow!("missing trie node")),
                    _ => Ok(()),
                }
            }
        })
        .await;
        assert_eq!(out, vec![(800, true)]);

        let mut retry_kinds = Vec::new();
        let mut final_outcomes = Vec::new();
        while let Ok(ev) = telem_rx.try_recv() {
            match ev {
                PipelineTelemetryEvent::RecoveryRetryAttemptFailed {
                    block_number,
                    attempt,
                    failure_kind,
                    ..
                } => {
                    retry_kinds.push((block_number, attempt, failure_kind));
                }
                PipelineTelemetryEvent::RecoveryOutcome {
                    block_number,
                    succeeded,
                    failure_kind,
                    ..
                } => {
                    final_outcomes.push((block_number, succeeded, failure_kind));
                }
                _ => {}
            }
        }
        assert_eq!(
            retry_kinds,
            vec![
                (800, 1, DataFailureKind::RateLimited),
                (800, 2, DataFailureKind::ArchiveUnavailable),
            ]
        );
        assert_eq!(final_outcomes, vec![(800, true, None)]);
    }

    fn mk_hdr(block_number: u64) -> BlockHeaderEvent {
        BlockHeaderEvent {
            block_number,
            provider_timestamp_secs: Some(1_700_000_000 + block_number),
            ws_received_at: Instant::now(),
        }
    }

    #[tokio::test]
    async fn test_handoff_scenarios_head_equality_gaps_buffered_and_duplicates() {
        // 1. Block arriving between HTTP head (1005) and WS subscription (first WS = 1007 -> 1006 recovered, 1007 realtime)
        {
            let backfill = LiveBackfillResult {
                stream_start: 1000,
                reconciled_head: 1005,
                succeeded_blocks: (1000..=1005).collect(),
                failed_blocks: vec![],
            };
            let mut delivery = BlockDeliveryTracker::default();
            let rec_coord = RecoveryCoordinator::new(100);
            let (rec_tx, mut rec_rx) = mpsc::channel(16);
            let (_sh_tx, mut sh_rx) = watch::channel(false);
            let pending = reconcile_startup_handoff(
                &backfill,
                &mut delivery,
                &rec_coord,
                &rec_tx,
                vec![mk_hdr(1007)],
                &mut sh_rx,
                None,
            )
            .await
            .unwrap();
            assert_eq!(pending.map(|e| e.block_number), Some(1007));
            assert_eq!(delivery.last_seen_block, Some(1007));
            assert_eq!(rec_rx.try_recv().unwrap(), 1006);
            assert!(rec_rx.try_recv().is_err());
        }

        // 2. Multiple blocks arriving while backfill runs ([1005, 1006, 1007, 1008])
        {
            let backfill = LiveBackfillResult {
                stream_start: 1000,
                reconciled_head: 1005,
                succeeded_blocks: (1000..=1005).collect(),
                failed_blocks: vec![],
            };
            let mut delivery = BlockDeliveryTracker::default();
            let rec_coord = RecoveryCoordinator::new(100);
            let (rec_tx, mut rec_rx) = mpsc::channel(16);
            let (_sh_tx, mut sh_rx) = watch::channel(false);
            let pending = reconcile_startup_handoff(
                &backfill,
                &mut delivery,
                &rec_coord,
                &rec_tx,
                vec![mk_hdr(1005), mk_hdr(1006), mk_hdr(1007), mk_hdr(1008)],
                &mut sh_rx,
                None,
            )
            .await
            .unwrap();
            assert_eq!(pending.map(|e| e.block_number), Some(1008));
            assert_eq!(rec_rx.try_recv().unwrap(), 1006);
            assert_eq!(rec_rx.try_recv().unwrap(), 1007);
            assert!(rec_rx.try_recv().is_err());
        }

        // 3. First WS header equals reconciled head (1005) -> deduplicated (None)
        {
            let backfill = LiveBackfillResult {
                stream_start: 1000,
                reconciled_head: 1005,
                succeeded_blocks: (1000..=1005).collect(),
                failed_blocks: vec![],
            };
            let mut delivery = BlockDeliveryTracker::default();
            let rec_coord = RecoveryCoordinator::new(100);
            let (rec_tx, mut rec_rx) = mpsc::channel(16);
            let (_sh_tx, mut sh_rx) = watch::channel(false);
            let pending = reconcile_startup_handoff(
                &backfill,
                &mut delivery,
                &rec_coord,
                &rec_tx,
                vec![mk_hdr(1005)],
                &mut sh_rx,
                None,
            )
            .await
            .unwrap();
            assert!(pending.is_none());
            assert_eq!(delivery.last_seen_block, Some(1005));
            assert!(rec_rx.try_recv().is_err());
        }

        // 4. First WS header several blocks beyond reconciled head (1009 vs 1005) -> gap 1006..=1008 queued
        {
            let backfill = LiveBackfillResult {
                stream_start: 1000,
                reconciled_head: 1005,
                succeeded_blocks: (1000..=1005).collect(),
                failed_blocks: vec![],
            };
            let mut delivery = BlockDeliveryTracker::default();
            let rec_coord = RecoveryCoordinator::new(100);
            let (rec_tx, mut rec_rx) = mpsc::channel(16);
            let (_sh_tx, mut sh_rx) = watch::channel(false);
            let pending = reconcile_startup_handoff(
                &backfill,
                &mut delivery,
                &rec_coord,
                &rec_tx,
                vec![mk_hdr(1009)],
                &mut sh_rx,
                None,
            )
            .await
            .unwrap();
            assert_eq!(pending.map(|e| e.block_number), Some(1009));
            let mut queued = Vec::new();
            while let Ok(b) = rec_rx.try_recv() {
                queued.push(b);
            }
            assert_eq!(queued, vec![1006, 1007, 1008]);
        }

        // 5. Duplicate headers already covered by startup backfill ([1003, 1004, 1005]) -> ignored
        {
            let backfill = LiveBackfillResult {
                stream_start: 1000,
                reconciled_head: 1005,
                succeeded_blocks: (1000..=1005).collect(),
                failed_blocks: vec![],
            };
            let mut delivery = BlockDeliveryTracker::default();
            let rec_coord = RecoveryCoordinator::new(100);
            let (rec_tx, mut rec_rx) = mpsc::channel(16);
            let (_sh_tx, mut sh_rx) = watch::channel(false);
            let pending = reconcile_startup_handoff(
                &backfill,
                &mut delivery,
                &rec_coord,
                &rec_tx,
                vec![mk_hdr(1003), mk_hdr(1004), mk_hdr(1005)],
                &mut sh_rx,
                None,
            )
            .await
            .unwrap();
            assert!(pending.is_none());
            assert!(rec_rx.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn test_failed_backfill_block_recovered_and_exhausted_retries() {
        let mut p = std::env::temp_dir();
        p.push(format!("cryp_backfill_retry_{}.db", std::process::id()));
        let db = p.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&db);

        // Part 1: Failed backfill block (1002) is scheduled via rec_coord, recovered, and advances cursor to 1005
        {
            let store = DataCompletenessStore::new(&db).unwrap();
            store
                .initialize_live_baseline(8453, "bf_retry_ok", 1000)
                .unwrap();
            drop(store);

            let cp = CheckpointPersistenceWorker::spawn(&db, 16).unwrap();
            let cp_handle = cp.handle().unwrap();
            let (_sh_tx, mut sh_rx) = watch::channel(false);

            let bf = prepare_and_backfill_live_stream(
                &db,
                &cp_handle,
                8453,
                "bf_retry_ok",
                1005,
                &mut sh_rx,
                None,
                |blk| async move {
                    if blk == 1002 {
                        Err(anyhow::anyhow!("429 Too Many Requests"))
                    } else {
                        Ok(())
                    }
                },
            )
            .await
            .unwrap();
            assert_eq!(bf.failed_blocks, vec![1002]);
            assert_eq!(bf.succeeded_blocks, vec![1000, 1001, 1003, 1004, 1005]);

            let mut delivery = BlockDeliveryTracker::default();
            let rec_coord = RecoveryCoordinator::new(100);
            let (rec_tx, mut rec_rx) = mpsc::channel(16);
            let _ = reconcile_startup_handoff(
                &bf,
                &mut delivery,
                &rec_coord,
                &rec_tx,
                vec![],
                &mut sh_rx,
                None,
            )
            .await
            .unwrap();
            let missed = rec_rx.try_recv().unwrap();
            assert_eq!(missed, 1002);
            // Duplicate enqueue for 1002 must be prevented
            assert!(!rec_coord.try_enqueue(1002, &rec_tx, None).await);

            let mut rec_tracker = BlockDeliveryTracker::default();
            assert!(rec_coord.try_start_work(missed, None).await);
            let out =
                recover_missed_blocks_with(&mut rec_tracker, &[missed], None, |_b, _id| async {
                    Ok(())
                })
                .await;
            assert_eq!(out, vec![(1002, true)]);
            enqueue_checkpoint_lossless(
                &cp_handle,
                8453,
                "bf_retry_ok",
                bf.stream_start,
                OPEN_ENDED_RANGE_END,
                missed,
            )
            .await
            .unwrap();
            rec_coord.finish_work(missed, true, None).await;

            drop(cp_handle);
            let st = cp.shutdown_and_drain().unwrap();
            assert_eq!(st.last_contiguous_block, Some(1005));
        }

        // Part 2: Exhausted retries on failed backfill block (2002) keep contiguous cursor blocked at 2001
        {
            let store = DataCompletenessStore::new(&db).unwrap();
            store
                .initialize_live_baseline(8453, "bf_retry_fail", 2000)
                .unwrap();
            drop(store);

            let cp = CheckpointPersistenceWorker::spawn(&db, 16).unwrap();
            let cp_handle = cp.handle().unwrap();
            let (_sh_tx, mut sh_rx) = watch::channel(false);

            let bf = prepare_and_backfill_live_stream(
                &db,
                &cp_handle,
                8453,
                "bf_retry_fail",
                2004,
                &mut sh_rx,
                None,
                |blk| async move {
                    if blk == 2002 {
                        Err(anyhow::anyhow!("missing trie node"))
                    } else {
                        Ok(())
                    }
                },
            )
            .await
            .unwrap();
            assert_eq!(bf.failed_blocks, vec![2002]);

            let mut delivery = BlockDeliveryTracker::default();
            let rec_coord = RecoveryCoordinator::new(100);
            let (rec_tx, mut rec_rx) = mpsc::channel(16);
            let _ = reconcile_startup_handoff(
                &bf,
                &mut delivery,
                &rec_coord,
                &rec_tx,
                vec![],
                &mut sh_rx,
                None,
            )
            .await
            .unwrap();
            let missed = rec_rx.try_recv().unwrap();
            let mut rec_tracker = BlockDeliveryTracker::default();
            assert!(rec_coord.try_start_work(missed, None).await);
            let out =
                recover_missed_blocks_with(&mut rec_tracker, &[missed], None, |_b, _id| async {
                    Err(anyhow::anyhow!("missing trie node"))
                })
                .await;
            assert_eq!(out, vec![(2002, false)]);
            rec_coord.finish_work(missed, false, None).await;

            drop(cp_handle);
            let st = cp.shutdown_and_drain().unwrap();
            assert_eq!(st.last_contiguous_block, Some(2001));
        }

        let _ = std::fs::remove_file(&db);
    }

    #[tokio::test]
    async fn test_async_checkpoint_queue_saturation_no_starvation() {
        let mut p = std::env::temp_dir();
        p.push(format!("cryp_async_cp_sat_{}.db", std::process::id()));
        let db = p.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&db);

        // Capacity=1 maximizes queue saturation while sibling Tokio task runs on the same current_thread runtime
        let cp = CheckpointPersistenceWorker::spawn(&db, 1).unwrap();
        let cp_handle = cp.handle().unwrap();

        let sibling_ticks = Arc::new(AtomicU64::new(0));
        let ticks_clone = Arc::clone(&sibling_ticks);
        let sibling = tokio::spawn(async move {
            for _ in 0..10 {
                ticks_clone.fetch_add(1, Ordering::Relaxed);
                tokio::task::yield_now().await;
            }
        });

        for blk in 100..=124 {
            enqueue_checkpoint_lossless(
                &cp_handle,
                8453,
                "async_sat",
                100,
                OPEN_ENDED_RANGE_END,
                blk,
            )
            .await
            .unwrap();
        }
        sibling.await.unwrap();
        assert_eq!(sibling_ticks.load(Ordering::Relaxed), 10);

        drop(cp_handle);
        let st = cp.shutdown_and_drain().unwrap();
        assert_eq!(st.persisted_blocks, 25);
        assert_eq!(st.last_contiguous_block, Some(124));

        let _ = std::fs::remove_file(&db);
    }

    #[tokio::test]
    async fn test_restart_after_partial_backfill_resumes_from_first_incomplete_block() {
        let mut p = std::env::temp_dir();
        p.push(format!("cryp_partial_bf_restart_{}.db", std::process::id()));
        let db = p.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&db);

        // Run 1: baseline=3000, head=3005, block 3003 fails -> 3004 & 3005 succeed, contiguous cursor stops at 3002
        {
            let store = DataCompletenessStore::new(&db).unwrap();
            store
                .initialize_live_baseline(8453, "partial_bf", 3000)
                .unwrap();
            drop(store);

            let cp = CheckpointPersistenceWorker::spawn(&db, 16).unwrap();
            let cp_handle = cp.handle().unwrap();
            let (_sh_tx, mut sh_rx) = watch::channel(false);
            let bf = prepare_and_backfill_live_stream(
                &db,
                &cp_handle,
                8453,
                "partial_bf",
                3005,
                &mut sh_rx,
                None,
                |blk| async move {
                    if blk == 3003 {
                        Err(anyhow::anyhow!("transient transport timeout"))
                    } else {
                        Ok(())
                    }
                },
            )
            .await
            .unwrap();
            assert_eq!(bf.failed_blocks, vec![3003]);
            drop(cp_handle);
            let st = cp.shutdown_and_drain().unwrap();
            assert_eq!(st.last_contiguous_block, Some(3002));
        }

        // Run 2 (restart): head=3006 -> resumes from 3003 (first genuinely incomplete block) and finishes through 3006
        {
            let cp = CheckpointPersistenceWorker::spawn(&db, 16).unwrap();
            let cp_handle = cp.handle().unwrap();
            let (_sh_tx, mut sh_rx) = watch::channel(false);
            let mut seen_run2 = Vec::new();
            let bf = prepare_and_backfill_live_stream(
                &db,
                &cp_handle,
                8453,
                "partial_bf",
                3006,
                &mut sh_rx,
                None,
                |blk| {
                    seen_run2.push(blk);
                    async move { Ok(()) }
                },
            )
            .await
            .unwrap();
            assert_eq!(seen_run2, vec![3003, 3004, 3005, 3006]);
            assert!(bf.failed_blocks.is_empty());
            drop(cp_handle);
            let st = cp.shutdown_and_drain().unwrap();
            assert_eq!(st.last_contiguous_block, Some(3006));
        }

        let _ = std::fs::remove_file(&db);
    }

    #[tokio::test]
    async fn test_lossless_reconcile_backfill_and_gap_under_queue_saturation() {
        // Capacity = 1 forces queue saturation while reconcile_startup_handoff schedules both
        // failed backfill blocks (1001, 1002, 1004) and intermediate missing blocks (1006, 1007).
        let backfill = LiveBackfillResult {
            stream_start: 1000,
            reconciled_head: 1005,
            succeeded_blocks: vec![1000, 1003, 1005],
            failed_blocks: vec![1001, 1002, 1004],
        };
        let mut delivery = BlockDeliveryTracker::default();
        let rec_coord = Arc::new(RecoveryCoordinator::new(100));
        let (rec_tx, mut rec_rx) = mpsc::channel(1);

        let coord_consumer = Arc::clone(&rec_coord);
        let drained = Arc::new(Mutex::new(Vec::new()));
        let drained_c = Arc::clone(&drained);
        let consumer = tokio::spawn(async move {
            while let Some(blk) = rec_rx.recv().await {
                assert!(coord_consumer.try_start_work(blk, None).await);
                tokio::time::sleep(Duration::from_millis(2)).await;
                drained_c.lock().await.push(blk);
                coord_consumer.finish_work(blk, true, None).await;
            }
        });

        let sibling_ticks = Arc::new(AtomicU64::new(0));
        let ticks_c = Arc::clone(&sibling_ticks);
        let sibling = tokio::spawn(async move {
            for _ in 0..8 {
                ticks_c.fetch_add(1, Ordering::Relaxed);
                tokio::task::yield_now().await;
            }
        });

        let (_sh_tx, mut sh_rx) = watch::channel(false);
        let pending = reconcile_startup_handoff(
            &backfill,
            &mut delivery,
            &rec_coord,
            &rec_tx,
            vec![mk_hdr(1008)],
            &mut sh_rx,
            None,
        )
        .await
        .unwrap();
        assert_eq!(pending.map(|e| e.block_number), Some(1008));

        sibling.await.unwrap();
        assert_eq!(sibling_ticks.load(Ordering::Relaxed), 8);

        drop(rec_tx);
        consumer.await.unwrap();

        let got = drained.lock().await.clone();
        assert_eq!(got, vec![1001, 1002, 1004, 1006, 1007]);
        assert!(rec_coord.queue_full_events.load(Ordering::Relaxed) >= 1);
        let st = rec_coord.state.lock().await;
        assert!(st.pending.is_empty());
        assert!(st.in_flight.is_empty());
        assert_eq!(st.scanned.len(), 8); // 1000,1003,1005 + 1001,1002,1004,1006,1007
    }

    #[tokio::test]
    async fn test_startup_handoff_and_realtime_scan_failures_recover_or_stay_blocked() {
        let mut p = std::env::temp_dir();
        p.push(format!("cryp_handoff_rt_fail_{}.db", std::process::id()));
        let db = p.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&db);

        let cfg = SystemConfig {
            rpc_url: "https://mainnet.base.org".to_string(),
            ws_url: None,
            private_key: shared::config::ANVIL_DEFAULT_KEY_0.to_string(),
            contract_address: format!("{:?}", Address::ZERO),
            balancer_vault: format!("{:?}", Address::ZERO),
            multicall3: format!("{:?}", Address::ZERO),
            gas_price_oracle: format!("{:?}", Address::ZERO),
            uniswap_v3_quoter: None,
            uniswap_v3_router: None,
            aerodrome_router: None,
            aerodrome_factory: None,
            aero_cl_quoter: None,
            aero_cl_router: None,
            enable_factory_scan: false,
            router_a: format!("{:?}", Address::ZERO),
            router_b: format!("{:?}", Address::ZERO),
            factory_a: format!("{:?}", Address::ZERO),
            factory_b: format!("{:?}", Address::ZERO),
            weth_address: format!("{:?}", Address::ZERO),
            target_tokens: vec![format!("{:?}", Address::ZERO)],
            loan_sizes_wei: vec![1_000_000],
            flash_loan_fee_bps: 0,
            dex_fee_bps: 60,
            poll_interval_ms: 3000,
            multicall_pace_ms: 0,
            multicall_max_concurrent: 4,
            eth_inr_rate: 300_000.0,
            usd_inr_rate: 85.0,
            chainlink_eth_usd: None,
            min_net_profit_inr: 1.0,
            max_gas_gwei: 0.5,
            max_daily_reverts: 3,
            max_signal_age_blocks: 2,
            prior_win_rate: 0.05,
            scale_out_target_inr: 1500.0,
            tax_db_path: db.clone(),
            tax_csv_path: String::new(),
            acquisition_from_block: None,
            acquisition_to_block: None,
            acquisition_dataset_kind: "handoff_rt_fail".to_string(),
            dry_run: true,
            research_mode: true,
        };

        let store = DataCompletenessStore::new(&db).unwrap();
        store
            .initialize_live_baseline(8453, "handoff_rt_fail", 1005)
            .unwrap();
        drop(store);

        let cp = CheckpointPersistenceWorker::spawn(&db, 16).unwrap();
        let cp_handle = cp.handle().unwrap();
        cp_handle
            .enqueue_block_completed(8453, "handoff_rt_fail", 1005, OPEN_ENDED_RANGE_END, 1005)
            .unwrap();

        let rec_coord = RecoveryCoordinator::new(100);
        let (rec_tx, mut rec_rx) = mpsc::channel(16);
        let (blk_tx, _blk_rx) = watch::channel(1005_u64);
        let (_sh_tx, mut sh_rx) = watch::channel(false);
        let (telem_tx, mut telem_rx) = mpsc::channel(32);
        let sink: TelemetrySink = (telem_tx, Arc::new(TelemetryCounters::default()));

        // 1. Startup-handoff exact-block scan (1006) fails -> classified & queued for recovery, NOT checkpointed
        handle_exact_block_scan_outcome(
            1006,
            Err(anyhow::anyhow!("missing trie node at 1006")),
            &rec_coord,
            &rec_tx,
            Some(&cp_handle),
            Some(1005),
            &cfg,
            &blk_tx,
            &mut sh_rx,
            Some(&sink),
        )
        .await
        .unwrap();
        assert_eq!(rec_rx.try_recv().unwrap(), 1006);
        let mut tracker = BlockDeliveryTracker::default();
        assert!(rec_coord.try_start_work(1006, None).await);
        let out_1006 =
            recover_missed_blocks_with(&mut tracker, &[1006], Some(&sink), |_b, _id| async {
                Ok(())
            })
            .await;
        assert_eq!(out_1006, vec![(1006, true)]);
        enqueue_checkpoint_lossless(
            &cp_handle,
            8453,
            "handoff_rt_fail",
            1005,
            OPEN_ENDED_RANGE_END,
            1006,
        )
        .await
        .unwrap();
        rec_coord.finish_work(1006, true, None).await;

        // 2. Startup-handoff / realtime block 1007 fails and exhausts retries -> cursor blocked at 1006
        handle_exact_block_scan_outcome(
            1007,
            Err(anyhow::anyhow!("429 Too Many Requests")),
            &rec_coord,
            &rec_tx,
            Some(&cp_handle),
            Some(1005),
            &cfg,
            &blk_tx,
            &mut sh_rx,
            Some(&sink),
        )
        .await
        .unwrap();
        assert_eq!(rec_rx.try_recv().unwrap(), 1007);
        assert!(rec_coord.try_start_work(1007, None).await);
        let out_1007 =
            recover_missed_blocks_with(&mut tracker, &[1007], Some(&sink), |_b, _id| async {
                Err(anyhow::anyhow!("429 Too Many Requests"))
            })
            .await;
        assert_eq!(out_1007, vec![(1007, false)]);
        rec_coord.finish_work(1007, false, None).await;

        // 3. Ordinary realtime block 1008 fails even though 1009 later succeeds -> 1008 recovered & checkpointed
        handle_exact_block_scan_outcome(
            1008,
            Err(anyhow::anyhow!("connection reset by peer")),
            &rec_coord,
            &rec_tx,
            Some(&cp_handle),
            Some(1005),
            &cfg,
            &blk_tx,
            &mut sh_rx,
            Some(&sink),
        )
        .await
        .unwrap();
        handle_exact_block_scan_outcome(
            1009,
            Ok(1009),
            &rec_coord,
            &rec_tx,
            Some(&cp_handle),
            Some(1005),
            &cfg,
            &blk_tx,
            &mut sh_rx,
            Some(&sink),
        )
        .await
        .unwrap();
        assert_eq!(rec_rx.try_recv().unwrap(), 1008);
        assert!(rec_coord.try_start_work(1008, None).await);
        let out_1008 =
            recover_missed_blocks_with(&mut tracker, &[1008], Some(&sink), |_b, _id| async {
                Ok(())
            })
            .await;
        assert_eq!(out_1008, vec![(1008, true)]);
        enqueue_checkpoint_lossless(
            &cp_handle,
            8453,
            "handoff_rt_fail",
            1005,
            OPEN_ENDED_RANGE_END,
            1008,
        )
        .await
        .unwrap();
        rec_coord.finish_work(1008, true, None).await;

        drop(cp_handle);
        let st = cp.shutdown_and_drain().unwrap();
        // 1007 exhausted retries so contiguous cursor must stay blocked at 1006 despite 1008 & 1009 succeeding
        assert_eq!(st.last_contiguous_block, Some(1006));

        let mut scan_failed_kinds = Vec::new();
        while let Ok(ev) = telem_rx.try_recv() {
            if let PipelineTelemetryEvent::BlockScanFailed {
                block_number,
                failure_kind,
                ..
            } = ev
            {
                scan_failed_kinds.push((block_number, failure_kind));
            }
        }
        assert_eq!(
            scan_failed_kinds,
            vec![
                (1006, DataFailureKind::ArchiveUnavailable),
                (1007, DataFailureKind::RateLimited),
                (1008, DataFailureKind::TransportError),
            ]
        );

        let _ = std::fs::remove_file(&db);
    }

    #[tokio::test]
    async fn test_duplicate_failure_and_shutdown_with_pending_recovery() {
        let mut p = std::env::temp_dir();
        p.push(format!("cryp_dup_shutdown_{}.db", std::process::id()));
        let db = p.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&db);

        let store = DataCompletenessStore::new(&db).unwrap();
        store
            .initialize_live_baseline(8453, "dup_shutdown", 2000)
            .unwrap();
        drop(store);

        let cp = CheckpointPersistenceWorker::spawn(&db, 8).unwrap();
        let cp_handle = cp.handle().unwrap();
        cp_handle
            .enqueue_block_completed(8453, "dup_shutdown", 2000, OPEN_ENDED_RANGE_END, 2000)
            .unwrap();

        let rec_coord = RecoveryCoordinator::new(100);
        let (rec_tx, mut rec_rx) = mpsc::channel(8);
        let (_sh_tx, mut sh_rx) = watch::channel(false);

        // Duplicate scheduling for 2001 only enqueues once
        assert!(rec_coord
            .enqueue_lossless(2001, &rec_tx, &mut sh_rx, None)
            .await
            .unwrap());
        assert!(!rec_coord
            .enqueue_lossless(2001, &rec_tx, &mut sh_rx, None)
            .await
            .unwrap());
        assert_eq!(rec_rx.try_recv().unwrap(), 2001);
        assert!(rec_rx.try_recv().is_err());

        // Simulate worker shutdown while 2001 was pending/in-flight (never finished/succeeded)
        assert!(rec_coord.try_start_work(2001, None).await);
        rec_coord.finish_work(2001, false, None).await;
        assert!(!rec_coord.state.lock().await.scanned.contains(&2001));

        drop(cp_handle);
        let st = cp.shutdown_and_drain().unwrap();
        assert_eq!(st.last_contiguous_block, Some(2000));

        let _ = std::fs::remove_file(&db);
    }

    // Phase 0.7.0.2.4 Tests A & B: Startup backlog exceeding capacity=1 with active recovery worker
    // (would deadlock if reconcile_startup_handoff ran before the recovery worker was spawned).
    #[tokio::test]
    async fn test_startup_backlog_exceeding_capacity_does_not_deadlock_with_active_worker() {
        let mut p = std::env::temp_dir();
        p.push(format!("cryp_startup_nodeadlock_{}.db", std::process::id()));
        let db = p.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&db);

        let store = DataCompletenessStore::new(&db).unwrap();
        store
            .initialize_live_baseline(8453, "startup_nodeadlock", 1000)
            .unwrap();
        drop(store);

        let cp = CheckpointPersistenceWorker::spawn(&db, 4).unwrap();
        let cp_handle = cp.handle().unwrap();
        enqueue_checkpoint_lossless(
            &cp_handle,
            8453,
            "startup_nodeadlock",
            1000,
            OPEN_ENDED_RANGE_END,
            1000,
        )
        .await
        .unwrap();

        let rec_coord = Arc::new(RecoveryCoordinator::new(200));
        let (rec_tx, mut rec_rx) = mpsc::channel(1); // capacity 1 << 16 failed/missing blocks
        let (_sh_tx, mut sh_rx) = watch::channel(false);
        let (stream_start_tx, stream_start_rx) = watch::channel(Some(1000_u64));

        // Spawn recovery consumer BEFORE reconcile_startup_handoff (production ordering in run_ws_monitor)
        let coord_w = Arc::clone(&rec_coord);
        let cp_w = cp_handle.clone();
        let mut sh_w = sh_rx.clone();
        let s_rx = stream_start_rx;
        let rec_worker = tokio::spawn(async move {
            let mut rec_delivery = BlockDeliveryTracker::default();
            while let Some(missed) = rec_rx.recv().await {
                let start = *s_rx.borrow();
                process_recovery_block(
                    missed,
                    &mut rec_delivery,
                    &coord_w,
                    Some(&cp_w),
                    start,
                    "startup_nodeadlock",
                    &mut sh_w,
                    None,
                    |_b, _id| async { Ok(()) },
                )
                .await?;
            }
            Ok::<(), anyhow::Error>(())
        });

        let backfill = LiveBackfillResult {
            stream_start: 1000,
            reconciled_head: 1015,
            succeeded_blocks: vec![1000],
            failed_blocks: (1001..=1015).collect(), // 15 failed backfill blocks on cap=1 channel
        };
        let mut delivery = BlockDeliveryTracker::default();

        // Must complete without deadlock within timeout; also schedules intermediate gaps 1016..=1018
        let pending = tokio::time::timeout(
            Duration::from_secs(5),
            reconcile_startup_handoff(
                &backfill,
                &mut delivery,
                &rec_coord,
                &rec_tx,
                vec![mk_hdr(1019)],
                &mut sh_rx,
                None,
            ),
        )
        .await
        .expect("startup handoff deadlocked")
        .unwrap();
        assert_eq!(pending.map(|e| e.block_number), Some(1019));
        enqueue_checkpoint_lossless_confirmed(
            &cp_handle,
            8453,
            "startup_nodeadlock",
            1000,
            OPEN_ENDED_RANGE_END,
            1019,
        )
        .await
        .unwrap();
        rec_coord.mark_realtime_scanned(1019).await;

        drop(stream_start_tx);
        drop(rec_tx);
        rec_worker.await.unwrap().unwrap();
        drop(cp_handle);

        let st = cp.shutdown_and_drain().unwrap();
        assert_eq!(st.last_contiguous_block, Some(1019));
        assert_eq!(rec_coord.state.lock().await.scanned.len(), 20); // 1000..=1019

        let _ = std::fs::remove_file(&db);
    }

    // Phase 0.7.0.2.4 Test C: Shutdown while producer is waiting on a full recovery queue
    #[tokio::test]
    async fn test_shutdown_while_waiting_on_full_recovery_queue_terminates_cleanly() {
        let rec_coord = Arc::new(RecoveryCoordinator::new(100));
        let (rec_tx, _rec_rx) = mpsc::channel(1);
        let (sh_tx, mut sh_rx) = watch::channel(false);

        // Fill capacity=1 channel with block 100
        assert!(rec_coord
            .enqueue_lossless(100, &rec_tx, &mut sh_rx, None)
            .await
            .unwrap());

        let coord_c = Arc::clone(&rec_coord);
        let tx_c = rec_tx.clone();
        let mut sh_c = sh_rx.clone();
        let producer =
            tokio::spawn(
                async move { coord_c.enqueue_lossless(101, &tx_c, &mut sh_c, None).await },
            );

        tokio::time::sleep(Duration::from_millis(15)).await;
        sh_tx.send(true).unwrap();

        let res = tokio::time::timeout(Duration::from_secs(2), producer)
            .await
            .expect("enqueue_lossless hung on shutdown")
            .unwrap();
        assert!(res.is_err());
        let st = rec_coord.state.lock().await;
        assert!(!st.scanned.contains(&101));
        assert!(!st.pending.contains(&101));
    }

    // Phase 0.7.0.2.4 Test D: Checkpoint persistence failure after successful scan
    #[tokio::test]
    async fn test_recovery_checkpoint_persistence_failure_prevents_scanned_and_propagates() {
        let mut p = std::env::temp_dir();
        p.push(format!("cryp_rec_cp_fail_{}.db", std::process::id()));
        let db = p.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&db);

        let store = DataCompletenessStore::new(&db).unwrap();
        store
            .initialize_live_baseline(8453, "rec_cp_fail", 2000)
            .unwrap();
        drop(store);

        let cp = CheckpointPersistenceWorker::spawn(&db, 8).unwrap();
        let cp_handle = cp.handle().unwrap();
        enqueue_checkpoint_lossless_confirmed(
            &cp_handle,
            8453,
            "rec_cp_fail",
            2000,
            OPEN_ENDED_RANGE_END,
            2000,
        )
        .await
        .unwrap();

        // Force SQLite write failure for subsequent recovery block 2001
        {
            let store = DataCompletenessStore::new(&db).unwrap();
            store.drop_completed_blocks_table_for_test().unwrap();
        }

        let rec_coord = RecoveryCoordinator::new(100);
        let (rec_tx, _rec_rx) = mpsc::channel(8);
        let (_sh_tx, mut sh_rx) = watch::channel(false);
        assert!(rec_coord
            .enqueue_lossless(2001, &rec_tx, &mut sh_rx, None)
            .await
            .unwrap());

        let mut rec_delivery = BlockDeliveryTracker::default();
        let err = process_recovery_block(
            2001,
            &mut rec_delivery,
            &rec_coord,
            Some(&cp_handle),
            Some(2000),
            "rec_cp_fail",
            &mut sh_rx,
            None,
            |_b, _id| async { Ok(()) }, // scan succeeds, checkpoint persistence fails!
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("Checkpoint SQLite write failed"));

        // Must NOT be marked scanned in RecoveryCoordinator
        {
            let st = rec_coord.state.lock().await;
            assert!(!st.scanned.contains(&2001));
            assert!(!st.in_flight.contains(&2001));
        }

        drop(cp_handle);
        let drain_err = cp.shutdown_and_drain().unwrap_err();
        assert!(drain_err.to_string().contains("write error"));

        let store = DataCompletenessStore::new(&db).unwrap();
        assert_eq!(
            store
                .latest_live_stream_checkpoint(8453, "rec_cp_fail")
                .unwrap(),
            Some((2000, OPEN_ENDED_RANGE_END, Some(2000)))
        );

        let _ = std::fs::remove_file(&db);
    }

    // Phase 0.7.0.2.4 Test E: Recovery cancellation during an in-flight scan
    #[tokio::test]
    async fn test_recovery_cancellation_during_inflight_scan_leaves_block_recoverable() {
        let rec_coord = Arc::new(RecoveryCoordinator::new(100));
        let (rec_tx, _rec_rx) = mpsc::channel(8);
        let (sh_tx, mut sh_rx) = watch::channel(false);
        assert!(rec_coord
            .enqueue_lossless(3002, &rec_tx, &mut sh_rx, None)
            .await
            .unwrap());

        let coord_c = Arc::clone(&rec_coord);
        let mut sh_c = sh_rx.clone();
        let worker = tokio::spawn(async move {
            let mut rec_delivery = BlockDeliveryTracker::default();
            process_recovery_block(
                3002,
                &mut rec_delivery,
                &coord_c,
                None,
                Some(3000),
                "cancel_inflight",
                &mut sh_c,
                None,
                |_b, _id| async {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    Ok(())
                },
            )
            .await
        });

        tokio::time::sleep(Duration::from_millis(20)).await;
        sh_tx.send(true).unwrap();

        let completed = tokio::time::timeout(Duration::from_secs(2), worker)
            .await
            .expect("in-flight recovery did not cancel promptly")
            .unwrap()
            .unwrap();
        assert!(!completed);

        let st = rec_coord.state.lock().await;
        assert!(!st.scanned.contains(&3002));
        assert!(!st.in_flight.contains(&3002));
    }

    // Phase 0.7.0.2.4 Test F: Closed recovery channel and duplicate saturation bounds
    #[tokio::test]
    async fn test_closed_recovery_channel_and_duplicate_saturation_bounds() {
        let rec_coord = RecoveryCoordinator::new(100);
        let (rec_tx, rec_rx) = mpsc::channel(2);
        let (_sh_tx, mut sh_rx) = watch::channel(false);
        drop(rec_rx);

        // Closed receiver must return Err immediately without spinning
        let err = tokio::time::timeout(
            Duration::from_secs(1),
            rec_coord.enqueue_lossless(4001, &rec_tx, &mut sh_rx, None),
        )
        .await
        .expect("enqueue_lossless spun on closed channel")
        .unwrap_err();
        assert!(err.to_string().contains("closed"));

        // Duplicate pending/in-flight/scanned deduplication on open bounded channel
        let (tx2, mut rx2) = mpsc::channel(2);
        assert!(rec_coord
            .enqueue_lossless(4002, &tx2, &mut sh_rx, None)
            .await
            .unwrap());
        assert!(!rec_coord
            .enqueue_lossless(4002, &tx2, &mut sh_rx, None)
            .await
            .unwrap());
        assert!(rec_coord.try_start_work(4002, None).await);
        assert!(!rec_coord
            .enqueue_lossless(4002, &tx2, &mut sh_rx, None)
            .await
            .unwrap());
        rec_coord.finish_work(4002, true, None).await;
        assert!(!rec_coord
            .enqueue_lossless(4002, &tx2, &mut sh_rx, None)
            .await
            .unwrap());
        assert_eq!(rx2.try_recv().unwrap(), 4002);
        assert!(rx2.try_recv().is_err());
    }

    fn test_monitor_cfg(db_path: &str, dataset_kind: &str) -> SystemConfig {
        SystemConfig {
            rpc_url: "https://mainnet.base.org".to_string(),
            ws_url: None,
            private_key: shared::config::ANVIL_DEFAULT_KEY_0.to_string(),
            contract_address: format!("{:?}", Address::ZERO),
            balancer_vault: format!("{:?}", Address::ZERO),
            multicall3: format!("{:?}", Address::ZERO),
            gas_price_oracle: format!("{:?}", Address::ZERO),
            uniswap_v3_quoter: None,
            uniswap_v3_router: None,
            aerodrome_router: None,
            aerodrome_factory: None,
            aero_cl_quoter: None,
            aero_cl_router: None,
            enable_factory_scan: false,
            router_a: format!("{:?}", Address::ZERO),
            router_b: format!("{:?}", Address::ZERO),
            factory_a: format!("{:?}", Address::ZERO),
            factory_b: format!("{:?}", Address::ZERO),
            weth_address: format!("{:?}", Address::ZERO),
            target_tokens: vec![format!("{:?}", Address::ZERO)],
            loan_sizes_wei: vec![1_000_000],
            flash_loan_fee_bps: 0,
            dex_fee_bps: 60,
            poll_interval_ms: 3000,
            multicall_pace_ms: 0,
            multicall_max_concurrent: 4,
            eth_inr_rate: 300_000.0,
            usd_inr_rate: 85.0,
            chainlink_eth_usd: None,
            min_net_profit_inr: 1.0,
            max_gas_gwei: 0.5,
            max_daily_reverts: 3,
            max_signal_age_blocks: 2,
            prior_win_rate: 0.05,
            scale_out_target_inr: 1500.0,
            tax_db_path: db_path.to_string(),
            tax_csv_path: String::new(),
            acquisition_from_block: None,
            acquisition_to_block: None,
            acquisition_dataset_kind: dataset_kind.to_string(),
            dry_run: true,
            research_mode: true,
        }
    }

    struct DropFlag(Arc<std::sync::atomic::AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    // Phase 0.7.0.2.5 Tests A & B: Actual production startup orchestration with rec_capacity=1
    // and 15 failed backfill blocks + 3 gap blocks completes without deadlock.
    #[tokio::test]
    async fn test_prod_orchestration_startup_backlog_exceeds_capacity_no_deadlock() {
        let mut p = std::env::temp_dir();
        p.push(format!("cryp_orch_backlog_{}.db", std::process::id()));
        let db = p.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&db);

        let store = DataCompletenessStore::new(&db).unwrap();
        store
            .initialize_live_baseline(8453, "orch_backlog", 1000)
            .unwrap();
        drop(store);

        let cp = CheckpointPersistenceWorker::spawn(&db, 8).unwrap();
        let cp_handle = cp.handle().unwrap();
        enqueue_checkpoint_lossless_confirmed(
            &cp_handle,
            8453,
            "orch_backlog",
            1000,
            OPEN_ENDED_RANGE_END,
            1000,
        )
        .await
        .unwrap();

        let cfg = test_monitor_cfg(&db, "orch_backlog");
        let (latest_tx, _latest_rx) = watch::channel(0_u64);
        let (sh_tx, mut sh_rx) = watch::channel(false);
        let (blk_tx, blk_rx) = mpsc::channel(32);

        // Pre-buffer WS header 1019 (gap 1016..=1018) while receiver stays alive until shutdown
        blk_tx.send(mk_hdr(1019)).await.unwrap();
        let recv_stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let recv_flag = Arc::clone(&recv_stopped);
        let recv_handle = tokio::spawn(async move {
            let _guard = DropFlag(recv_flag);
            let _keep_tx = blk_tx;
            std::future::pending::<()>().await;
        });

        let sh_trigger = sh_tx.clone();
        let recovered_blocks = Arc::new(Mutex::new(Vec::new()));
        let rec_c = Arc::clone(&recovered_blocks);

        let res = tokio::time::timeout(
            Duration::from_secs(5),
            run_ws_monitor_lifecycle(
                &cfg,
                1, // capacity = 1 << 18 failed/missing blocks
                Some(&cp_handle),
                &latest_tx,
                &mut sh_rx,
                None,
                Arc::new(AtomicU64::new(0)),
                recv_handle,
                blk_rx,
                || async { Ok(1015) },
                |blk, _| async move {
                    if (1001..=1015).contains(&blk) {
                        Err(anyhow::anyhow!("transient backfill failure at {blk}"))
                    } else {
                        Ok((blk, 0.0, String::new()))
                    }
                },
                move |blk, _bid| {
                    let rc = Arc::clone(&rec_c);
                    let sh = sh_trigger.clone();
                    async move {
                        let mut g = rc.lock().await;
                        g.push(blk);
                        if g.len() == 18 {
                            let _ = sh.send(true);
                        }
                        Ok(())
                    }
                },
            ),
        )
        .await
        .expect("run_ws_monitor_lifecycle deadlocked on startup backlog")
        .unwrap();
        let _ = res;

        assert!(recv_stopped.load(Ordering::SeqCst));
        assert_eq!(recovered_blocks.lock().await.len(), 18);
        drop(cp_handle);
        let st = cp.shutdown_and_drain().unwrap();
        assert_eq!(st.last_contiguous_block, Some(1019));

        let _ = std::fs::remove_file(&db);
    }

    // Phase 0.7.0.2.5 Test C: HTTP head acquisition failure stops and joins both spawned tasks
    #[tokio::test]
    async fn test_prod_orchestration_http_head_failure_stops_and_joins_tasks() {
        let mut p = std::env::temp_dir();
        p.push(format!("cryp_orch_head_fail_{}.db", std::process::id()));
        let db = p.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&db);

        let cp = CheckpointPersistenceWorker::spawn(&db, 4).unwrap();
        let cp_handle = cp.handle().unwrap();
        let cfg = test_monitor_cfg(&db, "orch_head_fail");
        let (latest_tx, _latest_rx) = watch::channel(0_u64);
        let (_sh_tx, mut sh_rx) = watch::channel(false);
        let (_blk_tx, blk_rx) = mpsc::channel(8);

        let recv_stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let recv_flag = Arc::clone(&recv_stopped);
        let recv_handle = tokio::spawn(async move {
            let _guard = DropFlag(recv_flag);
            std::future::pending::<()>().await;
        });

        let err = tokio::time::timeout(
            Duration::from_secs(3),
            run_ws_monitor_lifecycle(
                &cfg,
                4,
                Some(&cp_handle),
                &latest_tx,
                &mut sh_rx,
                None,
                Arc::new(AtomicU64::new(0)),
                recv_handle,
                blk_rx,
                || async {
                    tokio::task::yield_now().await;
                    Err(anyhow::anyhow!("head RPC unavailable"))
                },
                |blk, _| async move { Ok((blk, 0.0, String::new())) },
                |_blk, _bid| async move { Ok(()) },
            ),
        )
        .await
        .expect("timed out")
        .unwrap_err();

        assert!(err.to_string().contains("head RPC unavailable"));
        assert!(recv_stopped.load(Ordering::SeqCst));

        drop(cp_handle);
        let _ = cp.shutdown_and_drain().unwrap();
        let _ = std::fs::remove_file(&db);
    }

    // Phase 0.7.0.2.5 Test D: Backfill checkpoint failure stops and joins both spawned tasks
    #[tokio::test]
    async fn test_prod_orchestration_backfill_failure_stops_and_joins_tasks() {
        let mut p = std::env::temp_dir();
        p.push(format!("cryp_orch_bf_fail_{}.db", std::process::id()));
        let db = p.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&db);

        let store = DataCompletenessStore::new(&db).unwrap();
        store
            .initialize_live_baseline(8453, "orch_bf_fail", 1000)
            .unwrap();
        drop(store);

        let cp = CheckpointPersistenceWorker::spawn(&db, 4).unwrap();
        let cp_handle = cp.handle().unwrap();
        // Force SQLite write failure on first backfill block
        {
            let store = DataCompletenessStore::new(&db).unwrap();
            store.drop_completed_blocks_table_for_test().unwrap();
        }
        // Trigger a failed write so try_enqueue_block_completed fails fast during backfill
        let _ = cp_handle.enqueue_block_completed(
            8453,
            "orch_bf_fail",
            1000,
            OPEN_ENDED_RANGE_END,
            1000,
        );
        tokio::time::sleep(Duration::from_millis(20)).await;

        let cfg = test_monitor_cfg(&db, "orch_bf_fail");
        let (latest_tx, _latest_rx) = watch::channel(0_u64);
        let (_sh_tx, mut sh_rx) = watch::channel(false);
        let (_blk_tx, blk_rx) = mpsc::channel(8);

        let recv_stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let recv_flag = Arc::clone(&recv_stopped);
        let recv_handle = tokio::spawn(async move {
            let _guard = DropFlag(recv_flag);
            std::future::pending::<()>().await;
        });

        let err = tokio::time::timeout(
            Duration::from_secs(3),
            run_ws_monitor_lifecycle(
                &cfg,
                4,
                Some(&cp_handle),
                &latest_tx,
                &mut sh_rx,
                None,
                Arc::new(AtomicU64::new(0)),
                recv_handle,
                blk_rx,
                || async {
                    tokio::task::yield_now().await;
                    Ok(1002)
                },
                |blk, _| async move { Ok((blk, 0.0, String::new())) },
                |_blk, _bid| async move { Ok(()) },
            ),
        )
        .await
        .expect("timed out")
        .unwrap_err();

        assert!(err.to_string().contains("SQLite write failure"));
        assert!(recv_stopped.load(Ordering::SeqCst));

        drop(cp_handle);
        assert!(cp.shutdown_and_drain().is_err());
        let _ = std::fs::remove_file(&db);
    }

    // Phase 0.7.0.2.5 Test E: Startup reconciliation failure stops and joins both spawned tasks
    #[tokio::test]
    async fn test_prod_orchestration_reconcile_failure_stops_and_joins_tasks() {
        let mut p = std::env::temp_dir();
        p.push(format!("cryp_orch_rec_fail_{}.db", std::process::id()));
        let db = p.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&db);

        let store = DataCompletenessStore::new(&db).unwrap();
        store
            .initialize_live_baseline(8453, "orch_rec_fail", 1000)
            .unwrap();
        drop(store);

        let cp = CheckpointPersistenceWorker::spawn(&db, 4).unwrap();
        let cp_handle = cp.handle().unwrap();
        let cfg = test_monitor_cfg(&db, "orch_rec_fail");
        let (latest_tx, _latest_rx) = watch::channel(0_u64);
        let (sh_tx, mut sh_rx) = watch::channel(false);
        let (_blk_tx, blk_rx) = mpsc::channel(8);

        let recv_stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let recv_flag = Arc::clone(&recv_stopped);
        let recv_handle = tokio::spawn(async move {
            let _guard = DropFlag(recv_flag);
            std::future::pending::<()>().await;
        });

        let sh_trig = sh_tx.clone();
        // Recovery worker blocks on 1001 while sh_tx triggers shutdown -> reconcile_startup_handoff
        // fails on shutdown while trying to enqueue 1002..=1004 on capacity=1 channel!
        let err = tokio::time::timeout(
            Duration::from_secs(3),
            run_ws_monitor_lifecycle(
                &cfg,
                1,
                Some(&cp_handle),
                &latest_tx,
                &mut sh_rx,
                None,
                Arc::new(AtomicU64::new(0)),
                recv_handle,
                blk_rx,
                || async { Ok(1004) },
                |blk, _| async move { Err(anyhow::anyhow!("fail {blk}")) },
                move |_blk, _bid| {
                    let sh = sh_trig.clone();
                    async move {
                        let _ = sh.send(true);
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        Ok(())
                    }
                },
            ),
        )
        .await
        .expect("timed out")
        .unwrap_err();

        assert!(err.to_string().contains("Shutdown requested"));
        assert!(recv_stopped.load(Ordering::SeqCst));

        drop(cp_handle);
        let _ = cp.shutdown_and_drain().unwrap();
        let _ = std::fs::remove_file(&db);
    }

    // Phase 0.7.0.2.5 Test F: Recovery worker failure propagates and stops the WS receiver
    #[tokio::test]
    async fn test_prod_orchestration_recovery_worker_failure_propagates_and_stops_receiver() {
        let mut p = std::env::temp_dir();
        p.push(format!("cryp_orch_wkr_fail_{}.db", std::process::id()));
        let db = p.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&db);

        let store = DataCompletenessStore::new(&db).unwrap();
        store
            .initialize_live_baseline(8453, "orch_wkr_fail", 1000)
            .unwrap();
        drop(store);

        let cp = CheckpointPersistenceWorker::spawn(&db, 8).unwrap();
        let cp_handle = cp.handle().unwrap();
        let cfg = test_monitor_cfg(&db, "orch_wkr_fail");
        let (latest_tx, _latest_rx) = watch::channel(0_u64);
        let (_sh_tx, mut sh_rx) = watch::channel(false);
        let (blk_tx, blk_rx) = mpsc::channel(8);

        let recv_stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let recv_flag = Arc::clone(&recv_stopped);
        let recv_handle = tokio::spawn(async move {
            let _guard = DropFlag(recv_flag);
            let _keep_tx = blk_tx;
            std::future::pending::<()>().await;
        });

        let db_c = db.clone();
        let err = tokio::time::timeout(
            Duration::from_secs(3),
            run_ws_monitor_lifecycle(
                &cfg,
                4,
                Some(&cp_handle),
                &latest_tx,
                &mut sh_rx,
                None,
                Arc::new(AtomicU64::new(0)),
                recv_handle,
                blk_rx,
                || async { Ok(1001) },
                |blk, _| async move {
                    if blk == 1001 {
                        Err(anyhow::anyhow!("transient failure at 1001"))
                    } else {
                        Ok((blk, 0.0, String::new()))
                    }
                },
                move |_blk, _bid| {
                    let db_p = db_c.clone();
                    async move {
                        // Force recovery checkpoint persistence to fail
                        let store = DataCompletenessStore::new(&db_p).unwrap();
                        store.drop_completed_blocks_table_for_test().unwrap();
                        Ok(())
                    }
                },
            ),
        )
        .await
        .expect("monitor did not exit on recovery worker failure")
        .unwrap_err();

        assert!(err.to_string().contains("Checkpoint SQLite write failed"));
        assert!(recv_stopped.load(Ordering::SeqCst));

        drop(cp_handle);
        assert!(cp.shutdown_and_drain().is_err());
        let _ = std::fs::remove_file(&db);
    }

    // Phase 0.7.0.2.5 Tests G & H: Normal shutdown stops & joins both tasks and never marks
    // unfinished pending/in-flight recovery work as complete.
    #[tokio::test]
    async fn test_prod_orchestration_normal_shutdown_stops_tasks_and_keeps_pending_unmarked() {
        let mut p = std::env::temp_dir();
        p.push(format!("cryp_orch_norm_sd_{}.db", std::process::id()));
        let db = p.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&db);

        let store = DataCompletenessStore::new(&db).unwrap();
        store
            .initialize_live_baseline(8453, "orch_norm_sd", 1000)
            .unwrap();
        drop(store);

        let cp = CheckpointPersistenceWorker::spawn(&db, 8).unwrap();
        let cp_handle = cp.handle().unwrap();
        let cfg = test_monitor_cfg(&db, "orch_norm_sd");
        let (latest_tx, _latest_rx) = watch::channel(0_u64);
        let (sh_tx, mut sh_rx) = watch::channel(false);
        let (blk_tx, blk_rx) = mpsc::channel(8);

        let recv_stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let recv_flag = Arc::clone(&recv_stopped);
        let recv_handle = tokio::spawn(async move {
            let _guard = DropFlag(recv_flag);
            let _keep_tx = blk_tx;
            std::future::pending::<()>().await;
        });

        let sh_trig = sh_tx.clone();
        let res = tokio::time::timeout(
            Duration::from_secs(3),
            run_ws_monitor_lifecycle(
                &cfg,
                4,
                Some(&cp_handle),
                &latest_tx,
                &mut sh_rx,
                None,
                Arc::new(AtomicU64::new(0)),
                recv_handle,
                blk_rx,
                || async {
                    tokio::task::yield_now().await;
                    Ok(1002)
                },
                |blk, _| async move {
                    if blk == 1002 {
                        Err(anyhow::anyhow!("transient failure at 1002"))
                    } else {
                        Ok((blk, 0.0, String::new()))
                    }
                },
                move |_blk, _bid| {
                    let sh = sh_trig.clone();
                    async move {
                        let _ = sh.send(true);
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        Ok(())
                    }
                },
            ),
        )
        .await
        .expect("normal shutdown hung")
        .unwrap();
        let _ = res;

        assert!(recv_stopped.load(Ordering::SeqCst));
        drop(cp_handle);
        let st = cp.shutdown_and_drain().unwrap();
        // 1002 was interrupted mid-recovery -> must remain incomplete (cursor at 1001)
        assert_eq!(st.last_contiguous_block, Some(1001));

        let _ = std::fs::remove_file(&db);
    }

    // Phase 0.7.0.2.5 Requirement 3: Already-pending ack waiter returns Err when worker exits
    #[tokio::test]
    async fn test_checkpoint_ack_fails_if_worker_terminates_unexpectedly() {
        let ack = Arc::new(std::sync::atomic::AtomicU8::new(0));
        let exited = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let ack_w = Arc::clone(&ack);
        let exited_w = Arc::clone(&exited);
        let waiter = tokio::spawn(async move {
            await_checkpoint_ack(&ack_w, || exited_w.load(Ordering::Acquire), 100).await
        });

        tokio::time::sleep(Duration::from_millis(15)).await;
        exited.store(true, Ordering::Release);

        let err = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("await_checkpoint_ack hung after worker exit")
            .unwrap()
            .unwrap_err();
        assert!(err.to_string().contains("terminated unexpectedly"));
    }

    // Phase 0.7.0.2.5 Follow-up Test 2: Recovery worker panics during startup backpressure
    #[tokio::test]
    async fn test_prod_orchestration_recovery_worker_panic_during_startup_backpressure() {
        let mut p = std::env::temp_dir();
        p.push(format!("cryp_rec_panic_startup_{}.db", std::process::id()));
        let db = p.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&db);

        let store = DataCompletenessStore::new(&db).unwrap();
        store
            .initialize_live_baseline(8453, "rec_panic_startup", 1000)
            .unwrap();
        drop(store);

        let cp = CheckpointPersistenceWorker::spawn(&db, 8).unwrap();
        let cp_handle = cp.handle().unwrap();
        enqueue_checkpoint_lossless_confirmed(
            &cp_handle,
            8453,
            "rec_panic_startup",
            1000,
            OPEN_ENDED_RANGE_END,
            1000,
        )
        .await
        .unwrap();

        let cfg = test_monitor_cfg(&db, "rec_panic_startup");
        let (latest_tx, _latest_rx) = watch::channel(0_u64);
        let (_sh_tx, mut sh_rx) = watch::channel(false);
        let (blk_tx, blk_rx) = mpsc::channel(8);

        let recv_stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let recv_flag = Arc::clone(&recv_stopped);
        let recv_handle = tokio::spawn(async move {
            let _guard = DropFlag(recv_flag);
            let _keep_tx = blk_tx;
            std::future::pending::<()>().await;
        });

        let err = tokio::time::timeout(
            Duration::from_secs(3),
            run_ws_monitor_lifecycle(
                &cfg,
                1, // capacity = 1 << 15 failed backfill blocks
                Some(&cp_handle),
                &latest_tx,
                &mut sh_rx,
                None,
                Arc::new(AtomicU64::new(0)),
                recv_handle,
                blk_rx,
                || async { Ok(1015) },
                |blk, _| async move {
                    if (1001..=1015).contains(&blk) {
                        Err(anyhow::anyhow!("backfill fail {blk}"))
                    } else {
                        Ok((blk, 0.0, String::new()))
                    }
                },
                |blk, _bid| async move {
                    panic!("Simulated recovery worker panic on startup block {blk}");
                },
            ),
        )
        .await
        .expect("startup backpressure hung after recovery worker panic")
        .unwrap_err();

        let err_msg = format!("{err:#}");
        assert!(
            err_msg.contains("Recovery worker panicked"),
            "Expected recovery worker panic in error chain, got: {err_msg}"
        );
        assert!(recv_stopped.load(Ordering::SeqCst));

        drop(cp_handle);
        let st = cp.shutdown_and_drain().unwrap();
        assert_eq!(st.last_contiguous_block, Some(1000));

        let _ = std::fs::remove_file(&db);
    }

    // Phase 0.7.0.2.5 Follow-up Test 3: Recovery worker panics during normal monitoring
    #[tokio::test]
    async fn test_prod_orchestration_recovery_worker_panic_during_normal_monitoring() {
        let mut p = std::env::temp_dir();
        p.push(format!("cryp_rec_panic_norm_{}.db", std::process::id()));
        let db = p.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&db);

        let store = DataCompletenessStore::new(&db).unwrap();
        store
            .initialize_live_baseline(8453, "rec_panic_norm", 1000)
            .unwrap();
        drop(store);

        let cp = CheckpointPersistenceWorker::spawn(&db, 8).unwrap();
        let cp_handle = cp.handle().unwrap();
        let cfg = test_monitor_cfg(&db, "rec_panic_norm");
        let (latest_tx, _latest_rx) = watch::channel(0_u64);
        let (_sh_tx, mut sh_rx) = watch::channel(false);
        let (blk_tx, blk_rx) = mpsc::channel(8);

        let recv_stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let recv_flag = Arc::clone(&recv_stopped);
        let recv_handle = tokio::spawn(async move {
            let _guard = DropFlag(recv_flag);
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ = blk_tx.send(mk_hdr(1001)).await;
            tokio::time::sleep(Duration::from_millis(10)).await;
            // Gap at 1002 triggers recovery worker during normal monitoring
            let _ = blk_tx.send(mk_hdr(1003)).await;
            std::future::pending::<()>().await;
        });

        let err = tokio::time::timeout(
            Duration::from_secs(3),
            run_ws_monitor_lifecycle(
                &cfg,
                4,
                Some(&cp_handle),
                &latest_tx,
                &mut sh_rx,
                None,
                Arc::new(AtomicU64::new(0)),
                recv_handle,
                blk_rx,
                || async { Ok(1000) },
                |blk, _| async move { Ok((blk, 0.0, String::new())) },
                |blk, _bid| async move {
                    panic!("Simulated recovery worker panic during normal monitoring at {blk}");
                },
            ),
        )
        .await
        .expect("normal monitoring did not exit on recovery worker panic")
        .unwrap_err();

        assert!(err.to_string().contains("Recovery worker panicked"));
        assert!(recv_stopped.load(Ordering::SeqCst));

        drop(cp_handle);
        let st = cp.shutdown_and_drain().unwrap();
        // 1002 was never recovered -> cursor stops at 1001
        assert_eq!(st.last_contiguous_block, Some(1001));

        let _ = std::fs::remove_file(&db);
    }
}
