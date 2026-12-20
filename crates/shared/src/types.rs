use alloy::primitives::{Address, U256};
use serde::{Deserialize, Serialize};
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum DexKind {
    UniswapV2 = 0,
    UniswapV3 = 1,
    AerodromeV2 = 2,
    AerodromeCL = 3,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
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
    pub ingest_to_detect_us: u64,
}

#[derive(Debug, Clone)]
pub enum PipelineTelemetryEvent {
    BlockScanned {
        block_number: u64,
        pairs: usize,
        scan_us: u64,
        raw_candidates: usize,
        prefiltered_candidates: usize,
        best_spread_bps: f64,
    },
    SignalFilteredOut {
        block_number: u64,
        symbol: String,
        gross_wei: u128,
        min_cost_floor_wei: u128,
        prefilter_us: u64,
    },
    SignalSimulated {
        block_number: u64,
        symbol: String,
        approved: bool,
        net_inr: f64,
        ev_inr: f64,
        ingest_to_detect_us: u64,
        sim_us: u64,
        end_to_end_us: u64,
    },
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
