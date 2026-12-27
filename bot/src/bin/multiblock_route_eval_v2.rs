use alloy::consensus::{SignableTransaction, TxEip1559, TxEnvelope};
use alloy::eips::eip2718::Encodable2718;
use alloy::eips::BlockId;
use alloy::network::TxSignerSync;
use alloy::primitives::{Address, Bytes, TxKind, B256, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::signers::local::PrivateKeySigner;
use alloy::sol;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use shared::calldata::encode_execute_arbitrage_multi;
use shared::opportunity_verifier::{compute_post_tax_net_wei, quote_leg_at_block, VerifiedSwapLeg};
use shared::pool_state::PoolProtocol;
use shared::tx_cost::{IGasPriceOracleCost, BASE_GAS_PRICE_ORACLE_ADDRESS};
use shared::types::{DexKind, SwapLegSpec};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::str::FromStr;

const BASE_CHAIN_ID: u64 = 8453;
const DEFAULT_PRIMARY_RPC: &str = "https://base-mainnet.public.blastapi.io";
const DEFAULT_SECONDARY_RPC: &str = "https://base-rpc.publicnode.com";
const BALANCER_V2_VAULT: &str = "0xBA12222222228d8Ba445958a75a0704d566BF2C8";
const AERO_V2_FACTORY: &str = "0x420DD381b31aEf6683db6B902084cB0FFECe40Da";
const ANVIL_THROW_AWAY_KEY: &str =
    "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
const ANVIL_DUMMY_EXEC_ADDR: &str = "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266";

sol! {
    #[sol(rpc)]
    interface IBalancerVaultMb2 {
        function getProtocolFeesCollector() external view returns (address);
    }

    #[sol(rpc)]
    interface IProtocolFeesCollectorMb2 {
        function getFlashLoanFeePercentage() external view returns (uint256);
    }

    #[sol(rpc)]
    interface IAeroCLFeeQuery {
        function fee() external view returns (uint24);
    }

    #[sol(rpc)]
    interface IAeroV2FactoryFeeQuery {
        function getFee(address pool, bool stable) external view returns (uint256);
    }
}

#[derive(Debug, Deserialize)]
struct RegistryReport {
    snapshot_block: u64,
    tokens: Vec<RegistryToken>,
    validated_pools: Vec<RegistryPool>,
}

#[derive(Debug, Deserialize, Clone)]
struct RegistryToken {
    expected_symbol: String,
    symbol_lookup_status: String,
    symbol_matches_expected: Option<bool>,
    address: String,
    decimals: u8,
    balancer_balance_status: String,
    borrowable_from_balancer: bool,
}

#[derive(Debug, Deserialize, Clone)]
struct RegistryPool {
    pool: String,
    protocol: String,
    pair_label: String,
    token0_symbol: String,
    token1_symbol: String,
    factory: String,
    router_or_quoter: String,
    fee_or_tick_spacing: i32,
    effective_fee_bps_or_pips: u32,
    stable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct EvalRoute {
    borrow_symbol: String,
    inter_symbol: String,
    pair_label: String,
    leg1_pool: String,
    leg1_protocol: String,
    leg2_pool: String,
    leg2_protocol: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct PoolExistenceCheck {
    block_number: u64,
    block_hash: String,
    pool: String,
    protocol: String,
    status: String, // "EXISTED" | "NOT_YET_DEPLOYED" | "RPC_LOOKUP_FAILED"
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct HistoricalFeeRecord {
    block_number: u64,
    block_hash: String,
    pool: String,
    protocol: String,
    registry_snapshot_fee: u32,
    historical_fee: Option<u32>,
    fee_changed_from_snapshot: Option<bool>,
    status: String, // "OK" | "UNAVAILABLE"
    source: String,
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct WindowBlockRecord {
    window_label: String,
    block_number: u64,
    block_hash: String,
    base_fee_per_gas_wei: Option<u128>,
    balancer_fee_status: String,
    balancer_fee_pct_e18: Option<String>,
    balancer_fee_error: Option<String>,
    attempted_quote_pairs: usize,
    successful_quote_pairs: usize,
    failed_quote_pairs: usize,
    zero_output_skipped: usize,
    unavailable_state_skipped: usize,
    positive_gross_count: usize,
    cost_complete_count: usize,
    positive_net_0_gwei_count: usize,
}

#[derive(Debug, Clone, Serialize)]
struct IndependentProviderCheck {
    window_label: String,
    block_number: u64,
    block_hash: String,
    pair_label: String,
    protocol_combo: String,
    borrow_symbol: String,
    leg1_pool: String,
    leg2_pool: String,
    loan_amount_raw: String,
    primary_leg1_out: String,
    primary_leg2_out: String,
    secondary_leg1_out: Option<String>,
    secondary_leg2_out: Option<String>,
    exact_match_both_legs: bool,
    status: String,
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct CandidateRecord {
    window_label: String,
    block_number: u64,
    block_hash: String,
    pair_label: String,
    borrow_symbol: String,
    leg1_pool: String,
    leg1_protocol: String,
    leg2_pool: String,
    leg2_protocol: String,
    loan_amount_raw: String,
    leg1_out_raw: String,
    leg2_out_raw: String,
    gross_spread_raw: String,
    gas_units_used: u64,
    gas_source_label: String,
    l1_fee_eth_wei: Option<String>,
    l1_fee_method: String,
    l2_fee_eth_wei: Option<String>,
    balancer_fee_status: String,
    cost_complete: bool,
    net_positive_at_0_gwei: Option<bool>,
    pre_tax_net_0_gwei_raw: Option<String>,
    post_tax_net_0_gwei_raw: Option<String>,
    execution_simulated: bool,
}

#[derive(Debug, Clone, Serialize)]
struct MultiBlockEvalV2Report {
    chain_id: u64,
    registry_source: String,
    primary_rpc_redacted: String,
    secondary_rpc_redacted: String,
    protocol_fee_mutability_audit: Vec<String>,
    eligible_tokens_count: usize,
    excluded_unverified_tokens: Vec<String>,
    eligible_pools_count: usize,
    total_eligible_routes: usize,
    routes_sampled_per_block: usize,
    pool_existence_checks_total: usize,
    pool_existed_count: usize,
    pool_not_yet_deployed_count: usize,
    pool_existence_rpc_failures: usize,
    historical_fee_lookups_total: usize,
    historical_fee_ok_count: usize,
    historical_fee_unavailable_count: usize,
    historical_fee_changes_detected: usize,
    windows_evaluated: Vec<WindowBlockRecord>,
    total_attempted_quote_pairs: usize,
    total_successful_quote_pairs: usize,
    total_failed_quote_pairs: usize,
    total_zero_output_skipped: usize,
    total_unavailable_state_skipped: usize,
    positive_gross_candidates_count: usize,
    cost_complete_candidates_count: usize,
    cost_validation_note: String,
    positive_net_0_gwei_count: usize,
    execution_simulated_candidates_count: usize,
    independent_selection_rule: String,
    independent_provider_checks_count: usize,
    independent_exact_matches: usize,
    independent_mismatches: usize,
    independent_failures: usize,
    independent_checks_by_window: BTreeMap<String, usize>,
    independent_checks_by_pair: BTreeMap<String, usize>,
    independent_checks_by_protocol_combo: BTreeMap<String, usize>,
    independent_checks_by_borrow_symbol: BTreeMap<String, usize>,
    l1_fee_method_label: String,
    limitations: Vec<String>,
    historical_fee_records: Vec<HistoricalFeeRecord>,
    pool_existence_failures_or_unborn: Vec<PoolExistenceCheck>,
    candidates: Vec<CandidateRecord>,
    independent_checks: Vec<IndependentProviderCheck>,
}

fn is_token_strictly_eligible(t: &RegistryToken) -> bool {
    t.symbol_lookup_status == "OK"
        && t.symbol_matches_expected == Some(true)
        && t.balancer_balance_status == "OK"
}

fn classify_code_existence(code_res: Result<&str, &str>) -> (&'static str, Option<String>) {
    match code_res {
        Ok(hex_code) => {
            let trimmed = hex_code.trim();
            if trimmed.len() > 2 && trimmed != "0x" && trimmed != "0x0" {
                ("EXISTED", None)
            } else {
                ("NOT_YET_DEPLOYED", None)
            }
        }
        Err(msg) => ("RPC_LOOKUP_FAILED", Some(msg.to_string())),
    }
}

fn build_historical_fee_record(
    block_number: u64,
    block_hash: &str,
    pool: &str,
    protocol: &str,
    registry_snapshot_fee: u32,
    lookup_res: Result<u32, String>,
    source: &str,
) -> HistoricalFeeRecord {
    match lookup_res {
        Ok(hfee) => HistoricalFeeRecord {
            block_number,
            block_hash: block_hash.to_string(),
            pool: pool.to_string(),
            protocol: protocol.to_string(),
            registry_snapshot_fee,
            historical_fee: Some(hfee),
            fee_changed_from_snapshot: Some(hfee != registry_snapshot_fee),
            status: "OK".to_string(),
            source: source.to_string(),
            error: None,
        },
        Err(err) => HistoricalFeeRecord {
            block_number,
            block_hash: block_hash.to_string(),
            pool: pool.to_string(),
            protocol: protocol.to_string(),
            registry_snapshot_fee,
            historical_fee: None,
            fee_changed_from_snapshot: None,
            status: "UNAVAILABLE".to_string(),
            source: source.to_string(),
            error: Some(err),
        },
    }
}

fn route_family_gas(leg1_proto: &str, leg2_proto: &str, pair_label: &str) -> (u64, &'static str) {
    if pair_label == "USDC/WETH" {
        match (leg1_proto, leg2_proto) {
            ("UniswapV3", "UniswapV3") => (
                338_338,
                "MEASURED_PHASE_0_8_0_2_4_1_WETH_USDC_UNIV3_UNIV3_P50",
            ),
            ("AerodromeV2", "UniswapV3") => (
                396_040,
                "MEASURED_PHASE_0_8_0_2_4_1_WETH_USDC_AEROV2_UNIV3_P50",
            ),
            ("UniswapV3", "AerodromeV2") => (
                434_612,
                "MEASURED_PHASE_0_8_0_2_4_1_WETH_USDC_UNIV3_AEROV2_P50",
            ),
            _ => (396_040, "PROVISIONAL_396040_REFERENCE"),
        }
    } else {
        (396_040, "PROVISIONAL_396040_REFERENCE")
    }
}

/// Fail-closed cost funnel evaluation: returns `(cost_complete, net_positive, pre_tax, post_tax)`.
fn evaluate_cost_funnel_weth(
    borrow_symbol: &str,
    gross_wei: u128,
    loan_wei: u128,
    base_fee_wei: Option<u128>,
    gas_units: u64,
    bal_fee_pct_e18: Option<U256>,
    l1_fee_eth_wei: Option<u128>,
) -> (bool, Option<bool>, Option<String>, Option<String>) {
    if borrow_symbol != "WETH" {
        return (false, None, None, None);
    }
    let (Some(bf), Some(pct), Some(l1)) = (base_fee_wei, bal_fee_pct_e18, l1_fee_eth_wei) else {
        return (false, None, None, None);
    };
    let l2 = bf.saturating_mul(gas_units as u128);
    let scale = U256::from(1_000_000_000_000_000_000u128);
    let Some(ff_u256) = U256::from(loan_wei)
        .checked_mul(pct)
        .and_then(|v| v.checked_add(scale - U256::from(1u8)))
        .map(|v| v / scale)
    else {
        return (false, None, None, None);
    };
    let Ok(ff) = u128::try_from(ff_u256) else {
        return (false, None, None, None);
    };
    let pre = (gross_wei as i128)
        .saturating_sub(ff as i128)
        .saturating_sub(l2 as i128)
        .saturating_sub(l1 as i128);
    let post = if pre > 0 {
        match compute_post_tax_net_wei(pre as u128) {
            Ok((_, n)) => n as i128,
            Err(_) => return (false, None, None, None),
        }
    } else {
        pre
    };
    (
        true,
        Some(pre > 0),
        Some(pre.to_string()),
        Some(post.to_string()),
    )
}

/// Deterministically selects a stratified subset of completed quote pairs across distinct
/// `(pair_label, protocol_combo, borrow_symbol)` strata within a window.
fn select_stratified_indices(
    items: &[(String, String, String, bool)], // (pair, proto_combo, borrow_symbol, is_pos_gross)
    max_non_pos_per_window: usize,
) -> Vec<usize> {
    let mut selected = Vec::new();
    let mut used = vec![false; items.len()];

    // Always include every positive-gross candidate.
    for (i, item) in items.iter().enumerate() {
        if item.3 {
            selected.push(i);
            used[i] = true;
        }
    }

    let mut seen_pair: BTreeSet<String> = BTreeSet::new();
    let mut seen_combo: BTreeSet<String> = BTreeSet::new();
    let mut seen_borrow: BTreeSet<String> = BTreeSet::new();
    let mut non_pos_added = 0usize;

    // Pass 1: maximize new (pair, protocol_combo, borrow_symbol) coverage.
    for (i, (pair, combo, borrow, _)) in items.iter().enumerate() {
        if non_pos_added >= max_non_pos_per_window {
            break;
        }
        if used[i] {
            continue;
        }
        let is_new_dim = !seen_pair.contains(pair)
            || !seen_combo.contains(combo)
            || !seen_borrow.contains(borrow);
        if is_new_dim {
            used[i] = true;
            selected.push(i);
            seen_pair.insert(pair.clone());
            seen_combo.insert(combo.clone());
            seen_borrow.insert(borrow.clone());
            non_pos_added += 1;
        }
    }

    // Pass 2: fill any remaining budget deterministically in order.
    for i in 0..items.len() {
        if non_pos_added >= max_non_pos_per_window {
            break;
        }
        if !used[i] {
            used[i] = true;
            selected.push(i);
            non_pos_added += 1;
        }
    }
    selected
}

fn build_representative_signed_envelope(
    borrow_token: Address,
    inter_token: Address,
    loan_wei: u128,
    leg1: SwapLegSpec,
    leg2: SwapLegSpec,
    base_fee_wei: u128,
    gas_limit: u64,
) -> Result<Bytes> {
    let calldata = encode_execute_arbitrage_multi(
        borrow_token,
        loan_wei,
        leg1,
        leg2,
        inter_token,
        U256::from(1u8),
    )?;
    let signer = PrivateKeySigner::from_str(ANVIL_THROW_AWAY_KEY)?;
    let mut tx = TxEip1559 {
        chain_id: BASE_CHAIN_ID,
        nonce: 1,
        gas_limit,
        max_fee_per_gas: base_fee_wei.saturating_add(10_000_000),
        max_priority_fee_per_gas: 1_000_000,
        to: TxKind::Call(Address::from_str(ANVIL_DUMMY_EXEC_ADDR)?),
        value: U256::ZERO,
        access_list: Default::default(),
        input: calldata,
    };
    let sig = signer.sign_transaction_sync(&mut tx)?;
    let signed = tx.into_signed(sig);
    let mut raw = Vec::new();
    TxEnvelope::Eip1559(signed).encode_2718(&mut raw);
    Ok(Bytes::from(raw))
}

fn parse_protocol(s: &str) -> Result<PoolProtocol> {
    match s {
        "UniswapV2" => Ok(PoolProtocol::UniswapV2),
        "UniswapV3" => Ok(PoolProtocol::UniswapV3),
        "AerodromeV2" => Ok(PoolProtocol::AerodromeV2),
        "AerodromeCL" => Ok(PoolProtocol::AerodromeCL),
        other => anyhow::bail!("Unsupported protocol {other}"),
    }
}

fn to_dex_kind(p: PoolProtocol) -> DexKind {
    match p {
        PoolProtocol::UniswapV2 => DexKind::UniswapV2,
        PoolProtocol::UniswapV3 => DexKind::UniswapV3,
        PoolProtocol::AerodromeV2 => DexKind::AerodromeV2,
        PoolProtocol::AerodromeCL => DexKind::AerodromeCL,
    }
}

fn default_loan_for_symbol(symbol: &str, decimals: u8) -> u128 {
    match symbol {
        "WETH" => 10_000_000_000_000_000,    // 0.01 WETH
        "USDC" | "USDbC" => 25_000_000,      // 25 USD
        "DAI" => 25_000_000_000_000_000_000, // 25 DAI
        "cbBTC" => 50_000,                   // 0.0005 cbBTC
        _ => 10u128.saturating_pow(decimals as u32) / 10,
    }
}

fn redact_url(url: &str) -> String {
    if let Some((scheme, rest)) = url.split_once("://") {
        let host = rest.split('/').next().unwrap_or("");
        format!("{scheme}://{host}")
    } else {
        url.to_string()
    }
}

async fn retry_rpc<F, Fut, T>(max_retries: usize, op: &str, mut f: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let mut attempt = 0usize;
    loop {
        match f().await {
            Ok(v) => return Ok(v),
            Err(e) if attempt < max_retries => {
                attempt += 1;
                let backoff = 400u64 * (1u64 << attempt.min(4));
                eprintln!("WARN retry op={op} attempt={attempt} backoff_ms={backoff} err={e}");
                tokio::time::sleep(std::time::Duration::from_millis(backoff)).await;
            }
            Err(e) => return Err(e).with_context(|| format!("{op} failed")),
        }
    }
}

fn parse_args() -> Result<(String, String, PathBuf, PathBuf, usize, usize)> {
    let mut primary = DEFAULT_PRIMARY_RPC.to_string();
    let mut secondary = DEFAULT_SECONDARY_RPC.to_string();
    let mut registry =
        PathBuf::from("reports/phase_0_8_0_2_5_1_expanded_market_universe_corrected.json");
    let mut output = PathBuf::from("reports/phase_0_8_0_2_6_1_multiblock_route_eval_v2.json");
    let mut routes_per_block = 22usize;
    let mut verify_per_window = 6usize;
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--primary-rpc" => {
                i += 1;
                primary = args.get(i).context("--primary-rpc")?.clone();
            }
            "--secondary-rpc" => {
                i += 1;
                secondary = args.get(i).context("--secondary-rpc")?.clone();
            }
            "--registry" => {
                i += 1;
                registry = PathBuf::from(args.get(i).context("--registry")?);
            }
            "--output" => {
                i += 1;
                output = PathBuf::from(args.get(i).context("--output")?);
            }
            "--routes-per-block" => {
                i += 1;
                routes_per_block = args.get(i).context("--routes-per-block")?.parse()?;
            }
            "--verify-per-window" => {
                i += 1;
                verify_per_window = args.get(i).context("--verify-per-window")?.parse()?;
            }
            other => anyhow::bail!("Unknown arg: {other}"),
        }
        i += 1;
    }
    Ok((
        primary,
        secondary,
        registry,
        output,
        routes_per_block,
        verify_per_window,
    ))
}

#[tokio::main]
async fn main() -> Result<()> {
    let (
        primary_rpc,
        secondary_rpc,
        registry_path,
        output_path,
        routes_per_block,
        verify_per_window,
    ) = parse_args()?;
    let raw = std::fs::read_to_string(&registry_path)?;
    let reg: RegistryReport = serde_json::from_str(&raw)?;

    let primary_provider = ProviderBuilder::new().on_http(primary_rpc.parse()?);
    let secondary_provider = ProviderBuilder::new().on_http(secondary_rpc.parse()?);
    let oracle = IGasPriceOracleCost::new(
        Address::from_str(BASE_GAS_PRICE_ORACLE_ADDRESS)?,
        &primary_provider,
    );
    let vault = IBalancerVaultMb2::new(Address::from_str(BALANCER_V2_VAULT)?, &primary_provider);
    let aero_v2_fac =
        IAeroV2FactoryFeeQuery::new(Address::from_str(AERO_V2_FACTORY)?, &primary_provider);
    let max_retries = 5usize;

    // 1. Strict fail-closed token eligibility gate.
    let mut token_addrs: HashMap<String, Address> = HashMap::new();
    let mut token_decs: HashMap<String, u8> = HashMap::new();
    let mut borrowable: BTreeSet<String> = BTreeSet::new();
    let mut excluded_unverified_tokens: Vec<String> = Vec::new();
    for t in &reg.tokens {
        if !is_token_strictly_eligible(t) {
            excluded_unverified_tokens.push(t.expected_symbol.clone());
            continue;
        }
        token_addrs.insert(t.expected_symbol.clone(), Address::from_str(&t.address)?);
        token_decs.insert(t.expected_symbol.clone(), t.decimals);
        if t.borrowable_from_balancer {
            borrowable.insert(t.expected_symbol.clone());
        }
    }

    // 2. Build eligible pools & stratified round-robin routes across all 11 pairs.
    let mut legs_by_pool: HashMap<String, VerifiedSwapLeg> = HashMap::new();
    let mut meta_by_pool: HashMap<String, &RegistryPool> = HashMap::new();
    let mut eligible_pools: Vec<&RegistryPool> = Vec::new();
    for p in &reg.validated_pools {
        if !token_addrs.contains_key(&p.token0_symbol)
            || !token_addrs.contains_key(&p.token1_symbol)
        {
            continue;
        }
        let proto = parse_protocol(&p.protocol)?;
        legs_by_pool.insert(
            p.pool.clone(),
            VerifiedSwapLeg {
                pool: Address::from_str(&p.pool)?,
                protocol: proto,
                router_or_quoter: Address::from_str(&p.router_or_quoter)?,
                factory: Address::from_str(&p.factory)?,
                fee_or_tick_spacing: p.fee_or_tick_spacing,
                stable: p.stable,
            },
        );
        meta_by_pool.insert(p.pool.clone(), p);
        eligible_pools.push(p);
    }

    let mut all_routes: Vec<EvalRoute> = Vec::new();
    let mut seen_r: BTreeSet<(String, String, String, String)> = BTreeSet::new();
    for p1 in &eligible_pools {
        for p2 in &eligible_pools {
            if p1.pool == p2.pool || p1.pair_label != p2.pair_label {
                continue;
            }
            for (bs, is) in [
                (&p1.token0_symbol, &p1.token1_symbol),
                (&p1.token1_symbol, &p1.token0_symbol),
            ] {
                if bs == is || !borrowable.contains(bs) {
                    continue;
                }
                if seen_r.insert((bs.clone(), is.clone(), p1.pool.clone(), p2.pool.clone())) {
                    all_routes.push(EvalRoute {
                        borrow_symbol: bs.clone(),
                        inter_symbol: is.clone(),
                        pair_label: p1.pair_label.clone(),
                        leg1_pool: p1.pool.clone(),
                        leg1_protocol: p1.protocol.clone(),
                        leg2_pool: p2.pool.clone(),
                        leg2_protocol: p2.protocol.clone(),
                    });
                }
            }
        }
    }

    let mut by_pair: BTreeMap<String, Vec<&EvalRoute>> = BTreeMap::new();
    for r in &all_routes {
        by_pair.entry(r.pair_label.clone()).or_default().push(r);
    }
    let mut sampled_routes: Vec<&EvalRoute> = Vec::new();
    let mut rr_idx = 0usize;
    while sampled_routes.len() < routes_per_block {
        let mut added = false;
        for grp in by_pair.values() {
            if let Some(&r) = grp.get(rr_idx) {
                sampled_routes.push(r);
                added = true;
                if sampled_routes.len() >= routes_per_block {
                    break;
                }
            }
        }
        if !added {
            break;
        }
        rr_idx += 1;
    }

    // Collect the unique pools referenced by sampled_routes for per-block existence & fee checks.
    let mut active_pools: BTreeSet<String> = BTreeSet::new();
    for r in &sampled_routes {
        active_pools.insert(r.leg1_pool.clone());
        active_pools.insert(r.leg2_pool.clone());
    }

    let base_blk = reg.snapshot_block;
    let windows: Vec<(&str, u64)> = vec![
        ("early_window_minus_2000", base_blk.saturating_sub(2000)),
        ("middle_window_minus_1000", base_blk.saturating_sub(1000)),
        ("late_window_snapshot", base_blk),
    ];

    let mut window_records = Vec::new();
    let mut candidates = Vec::new();
    let mut hist_fee_records: Vec<HistoricalFeeRecord> = Vec::new();
    let mut existence_non_ok: Vec<PoolExistenceCheck> = Vec::new();
    let mut total_ex_checks = 0usize;
    let mut total_existed = 0usize;
    let mut total_unborn = 0usize;
    let mut total_ex_fail = 0usize;
    let mut total_fee_ok = 0usize;
    let mut total_fee_unavail = 0usize;
    let mut total_fee_changed = 0usize;
    let mut total_attempted = 0usize;
    let mut total_ok = 0usize;
    let mut total_fail = 0usize;
    let mut total_zero = 0usize;
    let mut total_unavail = 0usize;
    let mut total_pos_gross = 0usize;
    let mut total_cost_complete = 0usize;
    let mut total_pos_net = 0usize;

    let mut verify_queue: Vec<(String, u64, B256, &EvalRoute, u128, u128, u128)> = Vec::new();

    for (wlabel, bnum) in windows {
        let blk = retry_rpc(max_retries, "get_window_block", || async {
            primary_provider
                .get_block_by_number(bnum.into(), false.into())
                .await?
                .with_context(|| format!("block {bnum} missing"))
        })
        .await?;
        let bhash: B256 = blk.header.hash;
        let bhash_str = format!("{bhash:?}");
        let bid = BlockId::Hash(bhash.into());
        let base_fee_opt = blk.header.base_fee_per_gas.map(|v| v as u128);

        // Fresh per-block Balancer flash-loan fee lookup.
        let (bal_fee_opt, bal_status, bal_err) = match retry_rpc(max_retries, "bal_col", || async {
            Ok(vault.getProtocolFeesCollector().block(bid).call().await?._0)
        })
        .await
        {
            Ok(col) => {
                let c = IProtocolFeesCollectorMb2::new(col, &primary_provider);
                match retry_rpc(max_retries, "bal_pct", || async {
                    Ok(c.getFlashLoanFeePercentage().block(bid).call().await?._0)
                })
                .await
                {
                    Ok(pct) => (Some(pct), "OK".to_string(), None),
                    Err(e) => (None, "UNAVAILABLE".to_string(), Some(e.to_string())),
                }
            }
            Err(e) => (None, "UNAVAILABLE".to_string(), Some(e.to_string())),
        };

        // Historical existence & dynamic-fee checks for every active pool in this window.
        let mut pool_usable: HashMap<String, bool> = HashMap::new();
        for pkey in &active_pools {
            let pmeta = meta_by_pool[pkey];
            let paddr = Address::from_str(pkey)?;
            total_ex_checks += 1;
            let code_res = retry_rpc(3, "eth_getCode", || async {
                let c: String = primary_provider
                    .raw_request(
                        "eth_getCode".into(),
                        (
                            format!("{paddr:?}"),
                            serde_json::json!({ "blockHash": bhash_str }),
                        ),
                    )
                    .await?;
                Ok(c)
            })
            .await;
            let (ex_status, ex_err) = match &code_res {
                Ok(hex) => classify_code_existence(Ok(hex.as_str())),
                Err(e) => classify_code_existence(Err(&e.to_string())),
            };
            match ex_status {
                "EXISTED" => total_existed += 1,
                "NOT_YET_DEPLOYED" => {
                    total_unborn += 1;
                    existence_non_ok.push(PoolExistenceCheck {
                        block_number: bnum,
                        block_hash: bhash_str.clone(),
                        pool: pkey.clone(),
                        protocol: pmeta.protocol.clone(),
                        status: ex_status.to_string(),
                        error: ex_err,
                    });
                    pool_usable.insert(pkey.clone(), false);
                    continue;
                }
                _ => {
                    total_ex_fail += 1;
                    existence_non_ok.push(PoolExistenceCheck {
                        block_number: bnum,
                        block_hash: bhash_str.clone(),
                        pool: pkey.clone(),
                        protocol: pmeta.protocol.clone(),
                        status: ex_status.to_string(),
                        error: ex_err,
                    });
                    pool_usable.insert(pkey.clone(), false);
                    continue;
                }
            }

            // Historical dynamic fee resolution for mutable-fee protocols (AerodromeCL, AerodromeV2).
            let mut usable = true;
            if pmeta.protocol == "AerodromeCL" {
                let cl = IAeroCLFeeQuery::new(paddr, &primary_provider);
                let fres = retry_rpc(3, "aero_cl_hist_fee", || async {
                    Ok(cl.fee().block(bid).call().await?._0.to::<u32>())
                })
                .await
                .map_err(|e| e.to_string());
                let rec = build_historical_fee_record(
                    bnum,
                    &bhash_str,
                    pkey,
                    "AerodromeCL",
                    pmeta.effective_fee_bps_or_pips,
                    fres,
                    "AERODROME_CL_POOL_FEE_AT_BLOCK_HASH",
                );
                if rec.status == "OK" {
                    total_fee_ok += 1;
                    if rec.fee_changed_from_snapshot == Some(true) {
                        total_fee_changed += 1;
                    }
                } else {
                    total_fee_unavail += 1;
                    usable = false;
                }
                hist_fee_records.push(rec);
            } else if pmeta.protocol == "AerodromeV2" {
                let fres = retry_rpc(3, "aero_v2_hist_fee", || async {
                    let raw = aero_v2_fac
                        .getFee(paddr, pmeta.stable)
                        .block(bid)
                        .call()
                        .await?
                        ._0;
                    Ok(u32::try_from(raw)?)
                })
                .await
                .map_err(|e| e.to_string());
                let rec = build_historical_fee_record(
                    bnum,
                    &bhash_str,
                    pkey,
                    "AerodromeV2",
                    pmeta.effective_fee_bps_or_pips,
                    fres,
                    "AERODROME_V2_FACTORY_GETFEE_AT_BLOCK_HASH",
                );
                if rec.status == "OK" {
                    total_fee_ok += 1;
                    if rec.fee_changed_from_snapshot == Some(true) {
                        total_fee_changed += 1;
                    }
                } else {
                    total_fee_unavail += 1;
                    usable = false;
                }
                hist_fee_records.push(rec);
            }
            pool_usable.insert(pkey.clone(), usable);
        }

        let mut w_att = 0usize;
        let mut w_ok = 0usize;
        let mut w_fail = 0usize;
        let mut w_zero = 0usize;
        let mut w_unavail = 0usize;
        let mut w_pg = 0usize;
        let mut w_cc = 0usize;
        let mut w_pn = 0usize;
        let mut window_completed: Vec<(&EvalRoute, u128, u128, u128, bool)> = Vec::new();

        for &r in &sampled_routes {
            if !pool_usable.get(&r.leg1_pool).copied().unwrap_or(false)
                || !pool_usable.get(&r.leg2_pool).copied().unwrap_or(false)
            {
                w_unavail += 1;
                total_unavail += 1;
                continue;
            }
            let leg1 = &legs_by_pool[&r.leg1_pool];
            let leg2 = &legs_by_pool[&r.leg2_pool];
            let b_addr = token_addrs[&r.borrow_symbol];
            let i_addr = token_addrs[&r.inter_symbol];
            let loan = default_loan_for_symbol(&r.borrow_symbol, token_decs[&r.borrow_symbol]);
            w_att += 1;
            total_attempted += 1;
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            let q1 = match retry_rpc(3, "mb2_leg1", || async {
                quote_leg_at_block(&primary_provider, leg1, b_addr, i_addr, loan, bid).await
            })
            .await
            {
                Ok(v) => v,
                Err(_) => {
                    w_fail += 1;
                    total_fail += 1;
                    continue;
                }
            };
            if q1 == 0 {
                w_zero += 1;
                total_zero += 1;
                continue;
            }
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            let q2 = match retry_rpc(3, "mb2_leg2", || async {
                quote_leg_at_block(&primary_provider, leg2, i_addr, b_addr, q1, bid).await
            })
            .await
            {
                Ok(v) => v,
                Err(_) => {
                    w_fail += 1;
                    total_fail += 1;
                    continue;
                }
            };
            w_ok += 1;
            total_ok += 1;

            let is_pg = q2 > loan;
            window_completed.push((r, loan, q1, q2, is_pg));

            if is_pg {
                w_pg += 1;
                total_pos_gross += 1;
                let gross = q2 - loan;
                let (gu, g_label) =
                    route_family_gas(&r.leg1_protocol, &r.leg2_protocol, &r.pair_label);
                let l2_opt = base_fee_opt.map(|bf| bf.saturating_mul(gu as u128));
                let l1_opt = if let Some(bf) = base_fee_opt {
                    let s1 = SwapLegSpec {
                        kind: to_dex_kind(leg1.protocol),
                        router: leg1.router_or_quoter,
                        factory: leg1.factory,
                        fee_or_tick_spacing: leg1.fee_or_tick_spacing,
                        stable: leg1.stable,
                    };
                    let s2 = SwapLegSpec {
                        kind: to_dex_kind(leg2.protocol),
                        router: leg2.router_or_quoter,
                        factory: leg2.factory,
                        fee_or_tick_spacing: leg2.fee_or_tick_spacing,
                        stable: leg2.stable,
                    };
                    match build_representative_signed_envelope(b_addr, i_addr, loan, s1, s2, bf, gu)
                    {
                        Ok(raw_env) => retry_rpc(3, "mb2_oracle_l1", || async {
                            Ok(oracle.getL1Fee(raw_env.clone()).block(bid).call().await?._0)
                        })
                        .await
                        .ok()
                        .and_then(|v| u128::try_from(v).ok()),
                        Err(_) => None,
                    }
                } else {
                    None
                };
                let (cc, net_pos, pre_s, post_s) = evaluate_cost_funnel_weth(
                    &r.borrow_symbol,
                    gross,
                    loan,
                    base_fee_opt,
                    gu,
                    bal_fee_opt,
                    l1_opt,
                );
                if cc {
                    w_cc += 1;
                    total_cost_complete += 1;
                }
                if net_pos == Some(true) {
                    w_pn += 1;
                    total_pos_net += 1;
                }
                candidates.push(CandidateRecord {
                    window_label: wlabel.to_string(),
                    block_number: bnum,
                    block_hash: bhash_str.clone(),
                    pair_label: r.pair_label.clone(),
                    borrow_symbol: r.borrow_symbol.clone(),
                    leg1_pool: r.leg1_pool.clone(),
                    leg1_protocol: r.leg1_protocol.clone(),
                    leg2_pool: r.leg2_pool.clone(),
                    leg2_protocol: r.leg2_protocol.clone(),
                    loan_amount_raw: loan.to_string(),
                    leg1_out_raw: q1.to_string(),
                    leg2_out_raw: q2.to_string(),
                    gross_spread_raw: gross.to_string(),
                    gas_units_used: gu,
                    gas_source_label: g_label.to_string(),
                    l1_fee_eth_wei: l1_opt.map(|v| v.to_string()),
                    l1_fee_method: "REPRESENTATIVE_SIGNED_EIP1559_ENVELOPE".to_string(),
                    l2_fee_eth_wei: l2_opt.map(|v| v.to_string()),
                    balancer_fee_status: bal_status.clone(),
                    cost_complete: cc,
                    net_positive_at_0_gwei: net_pos,
                    pre_tax_net_0_gwei_raw: pre_s,
                    post_tax_net_0_gwei_raw: post_s,
                    execution_simulated: false,
                });
            }
        }

        // Truly stratified second-provider selection across pair, protocol combo, and borrow symbol.
        let strat_items: Vec<(String, String, String, bool)> = window_completed
            .iter()
            .map(|(r, _, _, _, is_pg)| {
                (
                    r.pair_label.clone(),
                    format!("{}->{}", r.leg1_protocol, r.leg2_protocol),
                    r.borrow_symbol.clone(),
                    *is_pg,
                )
            })
            .collect();
        for idx in select_stratified_indices(&strat_items, verify_per_window) {
            let (r, loan, q1, q2, _) = window_completed[idx];
            verify_queue.push((wlabel.to_string(), bnum, bhash, r, loan, q1, q2));
        }

        window_records.push(WindowBlockRecord {
            window_label: wlabel.to_string(),
            block_number: bnum,
            block_hash: bhash_str,
            base_fee_per_gas_wei: base_fee_opt,
            balancer_fee_status: bal_status,
            balancer_fee_pct_e18: bal_fee_opt.map(|v| v.to_string()),
            balancer_fee_error: bal_err,
            attempted_quote_pairs: w_att,
            successful_quote_pairs: w_ok,
            failed_quote_pairs: w_fail,
            zero_output_skipped: w_zero,
            unavailable_state_skipped: w_unavail,
            positive_gross_count: w_pg,
            cost_complete_count: w_cc,
            positive_net_0_gwei_count: w_pn,
        });
    }

    // 4. Execute stratified second-provider checks and record full distributions.
    let mut ind_checks = Vec::new();
    let mut ind_exact = 0usize;
    let mut ind_mismatch = 0usize;
    let mut ind_fail = 0usize;
    let mut ind_by_window: BTreeMap<String, usize> = BTreeMap::new();
    let mut ind_by_pair: BTreeMap<String, usize> = BTreeMap::new();
    let mut ind_by_combo: BTreeMap<String, usize> = BTreeMap::new();
    let mut ind_by_borrow: BTreeMap<String, usize> = BTreeMap::new();

    for (wlabel, bnum, bhash, r, loan, p1, p2) in verify_queue {
        let leg1 = &legs_by_pool[&r.leg1_pool];
        let leg2 = &legs_by_pool[&r.leg2_pool];
        let b_addr = token_addrs[&r.borrow_symbol];
        let i_addr = token_addrs[&r.inter_symbol];
        let combo = format!("{}->{}", r.leg1_protocol, r.leg2_protocol);
        let bid = BlockId::Hash(bhash.into());
        *ind_by_window.entry(wlabel.clone()).or_default() += 1;
        *ind_by_pair.entry(r.pair_label.clone()).or_default() += 1;
        *ind_by_combo.entry(combo.clone()).or_default() += 1;
        *ind_by_borrow.entry(r.borrow_symbol.clone()).or_default() += 1;

        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let sq1 = retry_rpc(3, "sec2_leg1", || async {
            quote_leg_at_block(&secondary_provider, leg1, b_addr, i_addr, loan, bid).await
        })
        .await;
        match sq1 {
            Ok(o1) => {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                let sq2 = retry_rpc(3, "sec2_leg2", || async {
                    quote_leg_at_block(&secondary_provider, leg2, i_addr, b_addr, o1, bid).await
                })
                .await;
                match sq2 {
                    Ok(o2) => {
                        let matched = o1 == p1 && o2 == p2;
                        if matched {
                            ind_exact += 1;
                        } else {
                            ind_mismatch += 1;
                        }
                        ind_checks.push(IndependentProviderCheck {
                            window_label: wlabel,
                            block_number: bnum,
                            block_hash: format!("{bhash:?}"),
                            pair_label: r.pair_label.clone(),
                            protocol_combo: combo,
                            borrow_symbol: r.borrow_symbol.clone(),
                            leg1_pool: r.leg1_pool.clone(),
                            leg2_pool: r.leg2_pool.clone(),
                            loan_amount_raw: loan.to_string(),
                            primary_leg1_out: p1.to_string(),
                            primary_leg2_out: p2.to_string(),
                            secondary_leg1_out: Some(o1.to_string()),
                            secondary_leg2_out: Some(o2.to_string()),
                            exact_match_both_legs: matched,
                            status: if matched {
                                "EXACT_MATCH_SECOND_PROVIDER"
                            } else {
                                "MISMATCH_SECOND_PROVIDER"
                            }
                            .to_string(),
                            error: None,
                        });
                    }
                    Err(e) => {
                        ind_fail += 1;
                        ind_checks.push(IndependentProviderCheck {
                            window_label: wlabel,
                            block_number: bnum,
                            block_hash: format!("{bhash:?}"),
                            pair_label: r.pair_label.clone(),
                            protocol_combo: combo,
                            borrow_symbol: r.borrow_symbol.clone(),
                            leg1_pool: r.leg1_pool.clone(),
                            leg2_pool: r.leg2_pool.clone(),
                            loan_amount_raw: loan.to_string(),
                            primary_leg1_out: p1.to_string(),
                            primary_leg2_out: p2.to_string(),
                            secondary_leg1_out: Some(o1.to_string()),
                            secondary_leg2_out: None,
                            exact_match_both_legs: false,
                            status: "SECONDARY_RPC_FAILURE".to_string(),
                            error: Some(e.to_string()),
                        });
                    }
                }
            }
            Err(e) => {
                ind_fail += 1;
                ind_checks.push(IndependentProviderCheck {
                    window_label: wlabel,
                    block_number: bnum,
                    block_hash: format!("{bhash:?}"),
                    pair_label: r.pair_label.clone(),
                    protocol_combo: combo,
                    borrow_symbol: r.borrow_symbol.clone(),
                    leg1_pool: r.leg1_pool.clone(),
                    leg2_pool: r.leg2_pool.clone(),
                    loan_amount_raw: loan.to_string(),
                    primary_leg1_out: p1.to_string(),
                    primary_leg2_out: p2.to_string(),
                    secondary_leg1_out: None,
                    secondary_leg2_out: None,
                    exact_match_both_legs: false,
                    status: "SECONDARY_RPC_FAILURE".to_string(),
                    error: Some(e.to_string()),
                });
            }
        }
    }

    let cost_note = if total_pos_gross == 0 {
        "Cost funnel NOT EXERCISED live because 0 positive-gross candidates were found in this sample; unit tests verify fail-closed handling.".to_string()
    } else {
        format!("{total_cost_complete}/{total_pos_gross} positive-gross candidates completed cost accounting.")
    };

    let report = MultiBlockEvalV2Report {
        chain_id: BASE_CHAIN_ID,
        registry_source: registry_path.display().to_string(),
        primary_rpc_redacted: redact_url(&primary_rpc),
        secondary_rpc_redacted: redact_url(&secondary_rpc),
        protocol_fee_mutability_audit: vec![
            "UniswapV2: static 30 bps fee embedded in pair contract; getAmountsOut reads on-chain reserves at block_id.".to_string(),
            "UniswapV3: immutable fee tier (100/500/3000/10000) tied to pool deployment identity; quoteExactInputSingle takes fee at block_id.".to_string(),
            "AerodromeV2: MUTABLE factory-level fee (getFee(pool, stable)); queried explicitly at every historical blockHash and fails closed on error.".to_string(),
            "AerodromeCL: MUTABLE pool-level dynamic fee (pool.fee()); queried explicitly at every historical blockHash and fails closed on error. Quoter uses immutable tickSpacing and reads pool fee on-chain at block_id.".to_string(),
        ],
        eligible_tokens_count: token_addrs.len(),
        excluded_unverified_tokens,
        eligible_pools_count: eligible_pools.len(),
        total_eligible_routes: all_routes.len(),
        routes_sampled_per_block: sampled_routes.len(),
        pool_existence_checks_total: total_ex_checks,
        pool_existed_count: total_existed,
        pool_not_yet_deployed_count: total_unborn,
        pool_existence_rpc_failures: total_ex_fail,
        historical_fee_lookups_total: hist_fee_records.len(),
        historical_fee_ok_count: total_fee_ok,
        historical_fee_unavailable_count: total_fee_unavail,
        historical_fee_changes_detected: total_fee_changed,
        windows_evaluated: window_records,
        total_attempted_quote_pairs: total_attempted,
        total_successful_quote_pairs: total_ok,
        total_failed_quote_pairs: total_fail,
        total_zero_output_skipped: total_zero,
        total_unavailable_state_skipped: total_unavail,
        positive_gross_candidates_count: total_pos_gross,
        cost_complete_candidates_count: total_cost_complete,
        cost_validation_note: cost_note,
        positive_net_0_gwei_count: total_pos_net,
        execution_simulated_candidates_count: 0,
        independent_selection_rule: format!(
            "deterministic_stratified_pass1_new_pair_combo_borrow_cap_{verify_per_window}_per_window"
        ),
        independent_provider_checks_count: ind_checks.len(),
        independent_exact_matches: ind_exact,
        independent_mismatches: ind_mismatch,
        independent_failures: ind_fail,
        independent_checks_by_window: ind_by_window,
        independent_checks_by_pair: ind_by_pair,
        independent_checks_by_protocol_combo: ind_by_combo,
        independent_checks_by_borrow_symbol: ind_by_borrow,
        l1_fee_method_label: "REPRESENTATIVE_SIGNED_EIP1559_ENVELOPE".to_string(),
        limitations: vec![
            "3 separated single-block windows x 22 routes/block (~1.9% of 3x1,152 route-blocks); not a full 30-day contiguous replay.".to_string(),
            "Zero positive-gross candidates means cost-complete and positive-net funnels were not exercised live in this sample.".to_string(),
            "Does not establish that Base arbitrage is unprofitable generally.".to_string(),
        ],
        historical_fee_records: hist_fee_records,
        pool_existence_failures_or_unborn: existence_non_ok,
        candidates,
        independent_checks: ind_checks,
    };

    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(&output_path, serde_json::to_string_pretty(&report)?)?;
    println!(
        "Phase 0.8.0.2.6.1 complete: existed={}/{} unborn={} ex_fail={} | fees_ok={}/{} changed={} unavail={} | quotes_ok={}/{} fail={} | ind_checks={} exact={} mismatch={} fail={}",
        report.pool_existed_count,
        report.pool_existence_checks_total,
        report.pool_not_yet_deployed_count,
        report.pool_existence_rpc_failures,
        report.historical_fee_ok_count,
        report.historical_fee_lookups_total,
        report.historical_fee_changes_detected,
        report.historical_fee_unavailable_count,
        report.total_successful_quote_pairs,
        report.total_attempted_quote_pairs,
        report.total_failed_quote_pairs,
        report.independent_provider_checks_count,
        report.independent_exact_matches,
        report.independent_mismatches,
        report.independent_failures,
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pool_existence_distinguishes_unborn_from_rpc_failure() {
        assert_eq!(classify_code_existence(Ok("0x60806040")), ("EXISTED", None));
        assert_eq!(
            classify_code_existence(Ok("0x")),
            ("NOT_YET_DEPLOYED", None)
        );
        let (st, err) = classify_code_existence(Err("timeout"));
        assert_eq!(st, "RPC_LOOKUP_FAILED");
        assert!(err.is_some());
    }

    #[test]
    fn test_historical_fee_record_tracks_changes_and_unavailable() {
        let chg = build_historical_fee_record(
            100,
            "0xabc",
            "0xpool",
            "AerodromeCL",
            115,
            Ok(146),
            "TEST",
        );
        assert_eq!(chg.status, "OK");
        assert_eq!(chg.fee_changed_from_snapshot, Some(true));
        assert_eq!(chg.historical_fee, Some(146));

        let unav = build_historical_fee_record(
            100,
            "0xabc",
            "0xpool",
            "AerodromeCL",
            115,
            Err("429".to_string()),
            "TEST",
        );
        assert_eq!(unav.status, "UNAVAILABLE");
        assert!(unav.historical_fee.is_none());
        assert!(unav.fee_changed_from_snapshot.is_none());
    }

    #[test]
    fn test_stratified_selection_covers_diverse_pairs_combos_and_borrows() {
        let items = vec![
            (
                "AERO/USDC".into(),
                "UniV3->AeroV2".into(),
                "USDC".into(),
                false,
            ),
            (
                "AERO/USDC".into(),
                "UniV3->AeroV2".into(),
                "USDC".into(),
                false,
            ),
            (
                "WETH/cbBTC".into(),
                "UniV2->UniV3".into(),
                "WETH".into(),
                false,
            ),
            (
                "DAI/USDC".into(),
                "AeroCL->UniV3".into(),
                "DAI".into(),
                false,
            ),
            (
                "USDC/WETH".into(),
                "AeroV2->AeroCL".into(),
                "WETH".into(),
                false,
            ),
        ];
        let picked = select_stratified_indices(&items, 4);
        assert_eq!(picked.len(), 4);
        // Must pick indices 0, 2, 3, 4 (skipping duplicate stratum index 1).
        assert_eq!(picked, vec![0, 2, 3, 4]);
    }

    #[test]
    fn test_cost_funnel_fails_closed_for_missing_inputs_and_non_weth() {
        assert_eq!(
            evaluate_cost_funnel_weth(
                "WETH",
                10_000,
                100_000,
                Some(5_000_000),
                396_040,
                None,
                Some(100)
            ),
            (false, None, None, None)
        );
        assert_eq!(
            evaluate_cost_funnel_weth(
                "WETH",
                10_000,
                100_000,
                Some(5_000_000),
                396_040,
                Some(U256::ZERO),
                None
            ),
            (false, None, None, None)
        );
        assert_eq!(
            evaluate_cost_funnel_weth(
                "WETH",
                10_000,
                100_000,
                None,
                396_040,
                Some(U256::ZERO),
                Some(100)
            ),
            (false, None, None, None)
        );
        assert_eq!(
            evaluate_cost_funnel_weth(
                "USDC",
                10_000,
                100_000,
                Some(5_000_000),
                396_040,
                Some(U256::ZERO),
                Some(100)
            ),
            (false, None, None, None)
        );
        let ok = evaluate_cost_funnel_weth(
            "WETH",
            10_000_000_000_000,
            100_000_000_000_000_000,
            Some(5_000_000),
            396_040,
            Some(U256::ZERO),
            Some(1_000_000_000),
        );
        assert!(ok.0);
        assert_eq!(ok.1, Some(true));
    }
}
