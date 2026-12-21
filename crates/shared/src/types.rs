use crate::completeness::DataFailureKind;
use alloy::primitives::{Address, U256};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum DexKind {
    UniswapV2 = 0,
    UniswapV3 = 1,
    AerodromeV2 = 2,
    AerodromeCL = 3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwapLegSpec {
    pub kind: DexKind,
    pub router: Address,
    pub factory: Address,
    pub fee_or_tick_spacing: i32,
    pub stable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchedPair {
    pub symbol: String,
    pub base_token: Address,
    pub quote_token: Address,
    pub router_a: Address,
    pub router_b: Address,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilteredCandidateRecord {
    pub block_number: u64,
    pub symbol: String,
    pub direction_label: String,
    pub base_token: Address,
    pub quote_token: Address,
    pub leg1: SwapLegSpec,
    pub leg2: SwapLegSpec,
    pub loan_wei: u128,
    pub expected_final_wei: u128,
    pub reason: String,
    pub gross_wei: u128,
    pub min_cost_floor_wei: u128,
    pub ratio_bps: u64,
    pub prefilter_us: u64,
}

#[derive(Debug, Clone)]
pub struct ArbitrageSignal {
    pub block_number: u64,
    pub pair: WatchedPair,
    pub leg1: SwapLegSpec,
    pub leg2: SwapLegSpec,
    pub direction_label: &'static str,
    pub candidate_loan_wei: u128,
    pub expected_final_wei: u128,
    pub detected_at: Instant,
    pub ws_rx_to_consume_us: Option<u64>,
    pub consume_to_scan_start_us: u64,
    pub rpc_quote_us: u64,
    pub rate_limit_sleep_us: u64,
    pub route_compute_us: u64,
    pub prefilter_us: u64,
    pub ingest_to_candidate_us: Option<u64>,
    pub is_recovery: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanMode {
    ExactBlock,
    LatestState,
}

impl ScanMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            ScanMode::ExactBlock => "EXACT_BLOCK",
            ScanMode::LatestState => "LATEST_STATE",
        }
    }
}

#[derive(Debug, Clone)]
pub enum PipelineTelemetryEvent {
    BlockScanned {
        block_number: u64,
        pairs: usize,
        is_recovery: bool,
        scan_mode: ScanMode,
        ws_rx_to_consume_us: Option<u64>,
        consume_to_scan_start_us: u64,
        rpc_quote_us: u64,
        rate_limit_sleep_us: u64,
        semaphore_wait_us: u64,
        leg1_batch_wall_us: u64,
        leg2_batch_wall_us: u64,
        total_scan_wall_us: u64,
        rpc_request_count: u64,
        rpc_request_start_interval_us: Vec<u64>,
        route_compute_us: u64,
        prefilter_us: u64,
        leg1_calls_total: usize,
        leg1_calls_ok: usize,
        leg2_calls_raw: usize,
        leg2_calls_total: usize,
        leg2_calls_ok: usize,
        usable_routes: usize,
        raw_candidates: usize,
        prefiltered_candidates: usize,
        best_spread_bps: f64,
    },
    HeadersCoalesced {
        skipped_count: u64,
        latest_block_number: u64,
    },
    BlockDeliveryIssue {
        kind: &'static str,
        block_number: u64,
        expected_block: u64,
        first_missing_block: u64,
        missing_count: u64,
        unrecovered_count: u64,
    },
    RecoveryRetryAttemptFailed {
        block_number: u64,
        attempt: u32,
        failure_kind: DataFailureKind,
        error_summary: String,
    },
    RecoveryOutcome {
        block_number: u64,
        succeeded: bool,
        failure_kind: Option<DataFailureKind>,
        error_summary: Option<String>,
    },
    RecoveryBacklogUpdated {
        enqueued_block: Option<u64>,
        dropped_block: Option<u64>,
        queued: usize,
        in_flight: usize,
        backlog_total: usize,
    },
    RpcBatchResult {
        rpc_errors: u64,
        rate_limit_429s: u64,
        retries: u64,
        failure_kinds: Vec<DataFailureKind>,
        sample_error: Option<String>,
    },
    SignalFilteredOut {
        block_number: u64,
        symbol: String,
        direction_label: &'static str,
        base_token: Address,
        quote_token: Address,
        leg1: SwapLegSpec,
        leg2: SwapLegSpec,
        loan_wei: u128,
        expected_final_wei: u128,
        reason: &'static str,
        gross_wei: u128,
        min_cost_floor_wei: u128,
        prefilter_us: u64,
    },
    SignalQueued {
        queue_depth: usize,
        queue_capacity: usize,
        backpressure: bool,
        send_wait_us: u64,
        send_failed: bool,
    },
    SignalStale {
        block_number: u64,
        latest_block: u64,
        reason: &'static str,
    },
    SignalRevalidated {
        orig_block: u64,
        fresh_block: u64,
        symbol: String,
        orig_gross_wei: u128,
        fresh_gross_wei: u128,
        reval_us: u64,
    },
    SignalRevalidationRejected {
        orig_block: u64,
        fresh_block: u64,
        symbol: String,
        reason: &'static str,
        reval_us: u64,
    },
    SignalSimFailed {
        block_number: u64,
        symbol: String,
        reason: &'static str,
    },
    BlockScanFailed {
        block_number: u64,
        is_recovery: bool,
        failure_kind: DataFailureKind,
        error_summary: Option<String>,
    },
    SignalSimulated {
        block_number: u64,
        symbol: String,
        approved: bool,
        net_inr: f64,
        ev_inr: f64,
        ingest_to_candidate_us: Option<u64>,
        signal_queue_wait_us: u64,
        sim_us: u64,
        total_header_to_sim_us: Option<u64>,
    },
}

#[derive(Debug, Default)]
pub struct TelemetryCounters {
    pub attempted: AtomicU64,
    pub delivered: AtomicU64,
    pub dropped: AtomicU64,
    pub ws_headers_received: AtomicU64,
    pub ws_headers_enqueued: AtomicU64,
    pub rt_rpc_starts: AtomicU64,
    pub rec_rpc_starts: AtomicU64,
}

impl TelemetryCounters {
    pub fn record_attempt(&self) {
        self.attempted.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_delivered(&self) {
        self.delivered.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_dropped(&self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Debug, Clone)]
pub struct SimulatedTrade {
    pub signal: ArbitrageSignal,
    pub estimated_gas_units: u64,
    pub gas_price_wei: u128,
    pub priority_fee_wei: u128,
    pub l1_data_fee_wei: u128,
    pub min_onchain_profit_wei: U256,
    pub eth_inr_rate: f64,
    pub gross_gain_inr: f64,
    pub tax_liability_inr: f64,
    pub gas_cost_inr: f64,
    pub l1_data_fee_inr: f64,
    pub dex_fees_inr: f64,
    pub flash_loan_fee_inr: f64,
    pub true_net_profit_inr: f64,
    pub expected_value_inr: f64,
    pub tds_1_pct_inr: f64,
}
