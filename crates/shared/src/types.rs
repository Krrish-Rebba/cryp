use alloy::primitives::{Address, U256};
use serde::{Deserialize, Serialize};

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
    pub first_router: Address,
    pub second_router: Address,
    pub direction_label: &'static str,
    pub candidate_loan_wei: u128,
    pub expected_final_wei: u128,
}

#[derive(Debug, Clone)]
pub struct SimulatedTrade {
    pub signal: ArbitrageSignal,
    pub estimated_gas_units: u64,
    pub gas_price_wei: u128,
    pub min_onchain_profit_wei: U256,
    pub gross_gain_inr: f64,
    pub tax_liability_inr: f64,
    pub gas_cost_inr: f64,
    pub dex_fees_inr: f64,
    pub flash_loan_fee_inr: f64,
    pub true_net_profit_inr: f64,
    pub tds_1_pct_inr: f64,
}
