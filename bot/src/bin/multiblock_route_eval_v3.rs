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
    interface IBalancerVaultMb3 {
        function getProtocolFeesCollector() external view returns (address);
    }

    #[sol(rpc)]
    interface IProtocolFeesCollectorMb3 {
        function getFlashLoanFeePercentage() external view returns (uint256);
    }

    #[sol(rpc)]
    interface IAeroCLFeeQuery3 {
        function fee() external view returns (uint24);
    }

    #[sol(rpc)]
    interface IAeroV2FactoryFeeQuery3 {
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
    protocol_combo: String,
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
    status: String, // "EXISTED" | "NOT_YET_DEPLOYED" | "INVALID_BYTECODE" | "RPC_LOOKUP_FAILED"
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct HistoricalFeeAuditRecord {
    block_number: u64,
    block_hash: String,
    pool: String,
    protocol: String,
    registry_snapshot_fee: u32,
    audit_fee_value: Option<u32>,
    audit_fee_source: String,
    quote_fee_consumption: String,
    fee_proven_matching_quote: bool,
    fee_changed_from_snapshot: Option<bool>,
    status: String, // "OK" | "UNAVAILABLE"
    error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CostFunnelResult {
    status: &'static str, // "COMPLETE_POSITIVE_NET" | "COMPLETE_NEGATIVE_NET" | "UNAVAILABLE_MISSING_INPUT" | "UNAVAILABLE_NON_WETH_NO_FX_RATE" | "OVERFLOW"
    cost_complete: bool,
    flash_fee_wei: Option<u128>,
    l2_fee_wei: Option<u128>,
    l1_fee_wei: Option<u128>,
    pre_tax_net_wei: Option<i128>,
    tax_wei: Option<u128>,
    post_tax_net_wei: Option<i128>,
}

#[derive(Debug, Clone, Serialize)]
struct WindowSummary {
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
struct IndependentCheck {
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
    protocol_combo: String,
    borrow_symbol: String,
    leg1_pool: String,
    leg2_pool: String,
    loan_amount_raw: String,
    leg1_out_raw: String,
    leg2_out_raw: String,
    gross_spread_raw: String,
    gas_units_used: u64,
    gas_source_label: String,
    l1_fee_method: String,
    cost_status: String,
    cost_complete: bool,
    pre_tax_net_0_gwei_raw: Option<String>,
    tax_0_gwei_raw: Option<String>,
    post_tax_net_0_gwei_raw: Option<String>,
    execution_simulated: bool,
}

#[derive(Debug, Clone, Serialize)]
struct MultiBlockEvalV3Report {
    chain_id: u64,
    registry_source: String,
    primary_rpc_redacted: String,
    secondary_rpc_redacted: String,
    eligible_tokens_count: usize,
    excluded_unverified_tokens: Vec<String>,
    total_registry_pools_checked: usize,
    total_eligible_routes: usize,
    distinct_protocol_combos_available: Vec<String>,
    distinct_protocol_combos_sampled: Vec<String>,
    unavailable_target_combos: Vec<String>,
    selection_rule: String,
    routes_sampled_per_block: usize,
    pool_existence_checks_total: usize,
    pool_existed_count: usize,
    pool_not_yet_deployed_count: usize,
    pool_invalid_bytecode_count: usize,
    pool_existence_rpc_failures: usize,
    historical_fee_lookups_total: usize,
    historical_fee_ok_count: usize,
    historical_fee_unavailable_count: usize,
    historical_fee_changes_detected: usize,
    historical_fee_by_protocol: BTreeMap<String, usize>,
    windows_evaluated: Vec<WindowSummary>,
    total_attempted_quote_pairs: usize,
    total_successful_quote_pairs: usize,
    total_failed_quote_pairs: usize,
    total_zero_output_skipped: usize,
    total_unavailable_state_skipped: usize,
    positive_gross_candidates_count: usize,
    cost_complete_candidates_count: usize,
    positive_net_0_gwei_count: usize,
    execution_simulated_candidates_count: usize,
    cost_validation_note: String,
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
    historical_fee_records: Vec<HistoricalFeeAuditRecord>,
    pool_existence_non_ok: Vec<PoolExistenceCheck>,
    candidates: Vec<CandidateRecord>,
    independent_checks: Vec<IndependentCheck>,
}

fn is_token_strictly_eligible(t: &RegistryToken) -> bool {
    t.symbol_lookup_status == "OK"
        && t.symbol_matches_expected == Some(true)
        && t.balancer_balance_status == "OK"
}

fn classify_code_existence_strict(code_res: Result<&str, &str>) -> (&'static str, Option<String>) {
    match code_res {
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed == "0x" || trimmed == "0x0" || trimmed.is_empty() {
                return ("NOT_YET_DEPLOYED", None);
            }
            let Some(hex_body) = trimmed.strip_prefix("0x") else {
                return ("INVALID_BYTECODE", Some("missing 0x prefix".to_string()));
            };
            if hex_body.len() % 2 != 0 || !hex_body.chars().all(|c| c.is_ascii_hexdigit()) {
                return (
                    "INVALID_BYTECODE",
                    Some("non-hex or odd-length bytecode".to_string()),
                );
            }
            ("EXISTED", None)
        }
        Err(msg) => ("RPC_LOOKUP_FAILED", Some(msg.to_string())),
    }
}

/// Deterministic protocol-first stratified selector:
/// Round 1 picks 1 route from EVERY distinct `protocol_combo` (rotating across unseen pairs &
/// borrow symbols so early pairs never exhaust the budget before protocol diversity is achieved).
/// Round 2 fills any remaining slots round-robin across remaining distinct `(pair, combo, borrow)`.
fn select_protocol_first_routes(all_routes: &[EvalRoute], budget: usize) -> Vec<EvalRoute> {
    let mut by_combo: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, r) in all_routes.iter().enumerate() {
        by_combo
            .entry(r.protocol_combo.clone())
            .or_default()
            .push(i);
    }

    let mut used = vec![false; all_routes.len()];
    let mut seen_pair: BTreeSet<String> = BTreeSet::new();
    let mut seen_borrow: BTreeSet<String> = BTreeSet::new();
    let mut selected = Vec::new();

    // Round 1: guarantee at least 1 route per distinct protocol combination present in universe.
    for indices in by_combo.values() {
        if selected.len() >= budget {
            break;
        }
        // Prefer an index introducing an unseen pair and/or unseen borrow symbol.
        let pick = indices
            .iter()
            .copied()
            .find(|&i| {
                !used[i]
                    && !seen_pair.contains(&all_routes[i].pair_label)
                    && !seen_borrow.contains(&all_routes[i].borrow_symbol)
            })
            .or_else(|| {
                indices
                    .iter()
                    .copied()
                    .find(|&i| !used[i] && !seen_pair.contains(&all_routes[i].pair_label))
            })
            .or_else(|| {
                indices
                    .iter()
                    .copied()
                    .find(|&i| !used[i] && !seen_borrow.contains(&all_routes[i].borrow_symbol))
            })
            .or_else(|| indices.iter().copied().find(|&i| !used[i]));

        if let Some(i) = pick {
            used[i] = true;
            seen_pair.insert(all_routes[i].pair_label.clone());
            seen_borrow.insert(all_routes[i].borrow_symbol.clone());
            selected.push(all_routes[i].clone());
        }
    }

    // Round 2: round-robin across combos to fill any remaining budget while rotating pairs.
    let mut cursor = 0usize;
    while selected.len() < budget {
        let mut added = false;
        for indices in by_combo.values() {
            if selected.len() >= budget {
                break;
            }
            if let Some(&i) = indices.get(cursor) {
                if !used[i] {
                    used[i] = true;
                    selected.push(all_routes[i].clone());
                    added = true;
                }
            }
        }
        if !added {
            // Scan linearly for any unused indices after cursor exhaustion.
            if let Some(pos) = used.iter().position(|&u| !u) {
                used[pos] = true;
                selected.push(all_routes[pos].clone());
            } else {
                break;
            }
        }
        cursor += 1;
    }

    selected
}

/// Checked-arithmetic cost-funnel evaluator with explicit `OVERFLOW` / `UNAVAILABLE` states.
/// Zero silent saturation or wrapping casts.
fn evaluate_cost_funnel_checked(
    borrow_symbol: &str,
    gross_wei: u128,
    loan_wei: u128,
    base_fee_wei: Option<u128>,
    gas_units: u64,
    bal_fee_pct_e18: Option<U256>,
    l1_fee_eth_wei: Option<u128>,
) -> CostFunnelResult {
    let empty = |status| CostFunnelResult {
        status,
        cost_complete: false,
        flash_fee_wei: None,
        l2_fee_wei: None,
        l1_fee_wei: None,
        pre_tax_net_wei: None,
        tax_wei: None,
        post_tax_net_wei: None,
    };

    if borrow_symbol != "WETH" {
        return empty("UNAVAILABLE_NON_WETH_NO_FX_RATE");
    }
    let (Some(bf), Some(pct), Some(l1)) = (base_fee_wei, bal_fee_pct_e18, l1_fee_eth_wei) else {
        return empty("UNAVAILABLE_MISSING_INPUT");
    };

    let Some(l2) = bf.checked_mul(gas_units as u128) else {
        return empty("OVERFLOW");
    };
    let scale = U256::from(1_000_000_000_000_000_000u128);
    let Some(ff_u256) = U256::from(loan_wei)
        .checked_mul(pct)
        .and_then(|v| v.checked_add(scale - U256::from(1u8)))
        .map(|v| v / scale)
    else {
        return empty("OVERFLOW");
    };
    let Ok(ff) = u128::try_from(ff_u256) else {
        return empty("OVERFLOW");
    };
    let Some(total_cost_u128) = ff.checked_add(l2).and_then(|v| v.checked_add(l1)) else {
        return empty("OVERFLOW");
    };
    let (Ok(gross_i), Ok(cost_i)) = (i128::try_from(gross_wei), i128::try_from(total_cost_u128))
    else {
        return empty("OVERFLOW");
    };
    let Some(pre) = gross_i.checked_sub(cost_i) else {
        return empty("OVERFLOW");
    };

    let (tax, post) = if pre > 0 {
        let Ok((t, net_u)) = compute_post_tax_net_wei(pre as u128) else {
            return empty("OVERFLOW");
        };
        let Ok(net_i) = i128::try_from(net_u) else {
            return empty("OVERFLOW");
        };
        (t, net_i)
    } else {
        (0, pre)
    };

    CostFunnelResult {
        status: if pre > 0 {
            "COMPLETE_POSITIVE_NET"
        } else {
            "COMPLETE_NEGATIVE_NET"
        },
        cost_complete: true,
        flash_fee_wei: Some(ff),
        l2_fee_wei: Some(l2),
        l1_fee_wei: Some(l1),
        pre_tax_net_wei: Some(pre),
        tax_wei: Some(tax),
        post_tax_net_wei: Some(post),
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

fn parse_args() -> Result<(String, String, PathBuf, PathBuf, usize)> {
    let mut primary = DEFAULT_PRIMARY_RPC.to_string();
    let mut secondary = DEFAULT_SECONDARY_RPC.to_string();
    let mut registry =
        PathBuf::from("reports/phase_0_8_0_2_5_1_expanded_market_universe_corrected.json");
    let mut output = PathBuf::from("reports/phase_0_8_0_2_6_2_protocol_stratified_eval_v3.json");
    let mut routes_per_block = 16usize;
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
            other => anyhow::bail!("Unknown arg: {other}"),
        }
        i += 1;
    }
    Ok((primary, secondary, registry, output, routes_per_block))
}

#[tokio::main]
async fn main() -> Result<()> {
    let (primary_rpc, secondary_rpc, registry_path, output_path, routes_per_block) = parse_args()?;
    let raw = std::fs::read_to_string(&registry_path)?;
    let reg: RegistryReport = serde_json::from_str(&raw)?;

    let primary_provider = ProviderBuilder::new().on_http(primary_rpc.parse()?);
    let secondary_provider = ProviderBuilder::new().on_http(secondary_rpc.parse()?);
    let oracle = IGasPriceOracleCost::new(
        Address::from_str(BASE_GAS_PRICE_ORACLE_ADDRESS)?,
        &primary_provider,
    );
    let vault = IBalancerVaultMb3::new(Address::from_str(BALANCER_V2_VAULT)?, &primary_provider);
    let aero_v2_fac =
        IAeroV2FactoryFeeQuery3::new(Address::from_str(AERO_V2_FACTORY)?, &primary_provider);
    let max_retries = 5usize;

    // 1. Strict token eligibility gate.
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

    // 2. Build all eligible pools & routes.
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
                        protocol_combo: format!("{}->{}", p1.protocol, p2.protocol),
                        leg1_pool: p1.pool.clone(),
                        leg1_protocol: p1.protocol.clone(),
                        leg2_pool: p2.pool.clone(),
                        leg2_protocol: p2.protocol.clone(),
                    });
                }
            }
        }
    }

    let avail_combos_set: BTreeSet<String> = all_routes
        .iter()
        .map(|r| r.protocol_combo.clone())
        .collect();
    let target_combos = [
        "UniswapV2->UniswapV3",
        "UniswapV3->UniswapV2",
        "AerodromeV2->AerodromeCL",
        "AerodromeCL->AerodromeV2",
        "AerodromeV2->UniswapV3",
        "UniswapV3->AerodromeV2",
        "AerodromeCL->UniswapV3",
        "UniswapV3->AerodromeCL",
        "UniswapV2->AerodromeV2",
        "AerodromeV2->UniswapV2",
        "UniswapV2->AerodromeCL",
        "AerodromeCL->UniswapV2",
    ];
    let unavailable_target_combos: Vec<String> = target_combos
        .iter()
        .filter(|&&c| !avail_combos_set.contains(c))
        .map(|s| s.to_string())
        .collect();

    // Protocol-first stratified selection guarantees EVERY available protocol combo is included!
    let sampled_routes = select_protocol_first_routes(&all_routes, routes_per_block);
    let sampled_combos: BTreeSet<String> = sampled_routes
        .iter()
        .map(|r| r.protocol_combo.clone())
        .collect();

    let base_blk = reg.snapshot_block;
    let windows: Vec<(&str, u64)> = vec![
        ("early_window_minus_2000", base_blk.saturating_sub(2000)),
        ("middle_window_minus_1000", base_blk.saturating_sub(1000)),
        ("late_window_snapshot", base_blk),
    ];

    let mut total_ex_checks = 0usize;
    let mut total_existed = 0usize;
    let mut total_unborn = 0usize;
    let mut total_invalid_bc = 0usize;
    let mut total_ex_fail = 0usize;
    let mut ex_non_ok: Vec<PoolExistenceCheck> = Vec::new();
    let mut hist_fee_records: Vec<HistoricalFeeAuditRecord> = Vec::new();
    let mut fee_ok = 0usize;
    let mut fee_unavail = 0usize;
    let mut fee_changed = 0usize;
    let mut fee_by_proto: BTreeMap<String, usize> = BTreeMap::new();

    let mut window_summaries = Vec::new();
    let mut candidates = Vec::new();
    let mut ind_checks = Vec::new();
    let mut ind_exact = 0usize;
    let mut ind_mismatch = 0usize;
    let mut ind_fail = 0usize;
    let mut ind_by_window: BTreeMap<String, usize> = BTreeMap::new();
    let mut ind_by_pair: BTreeMap<String, usize> = BTreeMap::new();
    let mut ind_by_combo: BTreeMap<String, usize> = BTreeMap::new();
    let mut ind_by_borrow: BTreeMap<String, usize> = BTreeMap::new();

    let mut total_att = 0usize;
    let mut total_ok = 0usize;
    let mut total_fail = 0usize;
    let mut total_zero = 0usize;
    let mut total_unavail = 0usize;
    let mut total_pg = 0usize;
    let mut total_cc = 0usize;
    let mut total_pn = 0usize;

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
                let c = IProtocolFeesCollectorMb3::new(col, &primary_provider);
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

        // Check historical existence for ALL 92 registry pools via batched eth_getCode calls!
        let mut pool_exists: HashMap<String, bool> = HashMap::new();
        for chunk in eligible_pools.chunks(23) {
            let mut batch = alloy::rpc::client::BatchRequest::new(primary_provider.client());
            let mut waiters = Vec::with_capacity(chunk.len());
            for p in chunk {
                let tag = serde_json::json!({ "blockHash": bhash_str });
                let w = batch.add_call::<_, String>("eth_getCode", &(p.pool.clone(), tag))?;
                waiters.push((p, w));
            }
            match batch.send().await {
                Ok(()) => {
                    for (p, w) in waiters {
                        total_ex_checks += 1;
                        let res = w.await;
                        let (st, err) = match &res {
                            Ok(s) => classify_code_existence_strict(Ok(s.as_str())),
                            Err(e) => classify_code_existence_strict(Err(&e.to_string())),
                        };
                        match st {
                            "EXISTED" => {
                                total_existed += 1;
                                pool_exists.insert(p.pool.clone(), true);
                            }
                            "NOT_YET_DEPLOYED" => {
                                total_unborn += 1;
                                pool_exists.insert(p.pool.clone(), false);
                                ex_non_ok.push(PoolExistenceCheck {
                                    block_number: bnum,
                                    block_hash: bhash_str.clone(),
                                    pool: p.pool.clone(),
                                    protocol: p.protocol.clone(),
                                    status: st.to_string(),
                                    error: err,
                                });
                            }
                            "INVALID_BYTECODE" => {
                                total_invalid_bc += 1;
                                pool_exists.insert(p.pool.clone(), false);
                                ex_non_ok.push(PoolExistenceCheck {
                                    block_number: bnum,
                                    block_hash: bhash_str.clone(),
                                    pool: p.pool.clone(),
                                    protocol: p.protocol.clone(),
                                    status: st.to_string(),
                                    error: err,
                                });
                            }
                            _ => {
                                total_ex_fail += 1;
                                pool_exists.insert(p.pool.clone(), false);
                                ex_non_ok.push(PoolExistenceCheck {
                                    block_number: bnum,
                                    block_hash: bhash_str.clone(),
                                    pool: p.pool.clone(),
                                    protocol: p.protocol.clone(),
                                    status: st.to_string(),
                                    error: err,
                                });
                            }
                        }
                    }
                }
                Err(e) => {
                    for (p, _) in waiters {
                        total_ex_checks += 1;
                        total_ex_fail += 1;
                        pool_exists.insert(p.pool.clone(), false);
                        ex_non_ok.push(PoolExistenceCheck {
                            block_number: bnum,
                            block_hash: bhash_str.clone(),
                            pool: p.pool.clone(),
                            protocol: p.protocol.clone(),
                            status: "RPC_LOOKUP_FAILED".to_string(),
                            error: Some(e.to_string()),
                        });
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }

        // Resolve mutable historical fees for EVERY AerodromeCL & AerodromeV2 pool used in sampled_routes!
        let mut active_aero: BTreeSet<String> = BTreeSet::new();
        for r in &sampled_routes {
            if matches!(r.leg1_protocol.as_str(), "AerodromeCL" | "AerodromeV2") {
                active_aero.insert(r.leg1_pool.clone());
            }
            if matches!(r.leg2_protocol.as_str(), "AerodromeCL" | "AerodromeV2") {
                active_aero.insert(r.leg2_pool.clone());
            }
        }
        let mut aero_fee_ok: HashMap<String, bool> = HashMap::new();
        for pkey in &active_aero {
            if !pool_exists.get(pkey).copied().unwrap_or(false) {
                aero_fee_ok.insert(pkey.clone(), false);
                continue;
            }
            let pmeta = meta_by_pool[pkey];
            let paddr = Address::from_str(pkey)?;
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            let (fres, src) = if pmeta.protocol == "AerodromeCL" {
                let cl = IAeroCLFeeQuery3::new(paddr, &primary_provider);
                (
                    retry_rpc(3, "aero_cl_fee_v3", || async {
                        Ok(cl.fee().block(bid).call().await?._0.to::<u32>())
                    })
                    .await
                    .map_err(|e| e.to_string()),
                    "AERODROME_CL_POOL_FEE_AT_BLOCK_HASH",
                )
            } else {
                (
                    retry_rpc(3, "aero_v2_fee_v3", || async {
                        let raw = aero_v2_fac
                            .getFee(paddr, pmeta.stable)
                            .block(bid)
                            .call()
                            .await?
                            ._0;
                        Ok(u32::try_from(raw)?)
                    })
                    .await
                    .map_err(|e| e.to_string()),
                    "AERODROME_V2_FACTORY_GETFEE_AT_BLOCK_HASH",
                )
            };
            *fee_by_proto.entry(pmeta.protocol.clone()).or_default() += 1;
            match fres {
                Ok(hfee) => {
                    fee_ok += 1;
                    let changed = hfee != pmeta.effective_fee_bps_or_pips;
                    if changed {
                        fee_changed += 1;
                    }
                    aero_fee_ok.insert(pkey.clone(), true);
                    hist_fee_records.push(HistoricalFeeAuditRecord {
                        block_number: bnum,
                        block_hash: bhash_str.clone(),
                        pool: pkey.clone(),
                        protocol: pmeta.protocol.clone(),
                        registry_snapshot_fee: pmeta.effective_fee_bps_or_pips,
                        audit_fee_value: Some(hfee),
                        audit_fee_source: src.to_string(),
                        quote_fee_consumption: "INTERNAL_ONCHAIN_ROUTER_OR_QUOTER_AT_BLOCK_HASH"
                            .to_string(),
                        fee_proven_matching_quote: false, // audit call does not pass fee into quote helper
                        fee_changed_from_snapshot: Some(changed),
                        status: "OK".to_string(),
                        error: None,
                    });
                }
                Err(err) => {
                    fee_unavail += 1;
                    aero_fee_ok.insert(pkey.clone(), false);
                    hist_fee_records.push(HistoricalFeeAuditRecord {
                        block_number: bnum,
                        block_hash: bhash_str.clone(),
                        pool: pkey.clone(),
                        protocol: pmeta.protocol.clone(),
                        registry_snapshot_fee: pmeta.effective_fee_bps_or_pips,
                        audit_fee_value: None,
                        audit_fee_source: src.to_string(),
                        quote_fee_consumption: "BLOCKED_FAIL_CLOSED_ON_UNAVAILABLE_AUDIT_FEE"
                            .to_string(),
                        fee_proven_matching_quote: false,
                        fee_changed_from_snapshot: None,
                        status: "UNAVAILABLE".to_string(),
                        error: Some(err),
                    });
                }
            }
        }

        let mut w_att = 0usize;
        let mut w_ok = 0usize;
        let mut w_fail = 0usize;
        let mut w_zero = 0usize;
        let mut w_unavail = 0usize;
        let mut w_pg = 0usize;
        let mut w_cc = 0usize;
        let mut w_pn = 0usize;

        for r in &sampled_routes {
            let p1_ok = pool_exists.get(&r.leg1_pool).copied().unwrap_or(false)
                && aero_fee_ok.get(&r.leg1_pool).copied().unwrap_or(true);
            let p2_ok = pool_exists.get(&r.leg2_pool).copied().unwrap_or(false)
                && aero_fee_ok.get(&r.leg2_pool).copied().unwrap_or(true);
            if !p1_ok || !p2_ok {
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
            total_att += 1;
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            let q1 = match retry_rpc(3, "mb3_leg1", || async {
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
            let q2 = match retry_rpc(3, "mb3_leg2", || async {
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

            // Cross-verify EVERY sampled protocol-stratified route against second provider!
            *ind_by_window.entry(wlabel.to_string()).or_default() += 1;
            *ind_by_pair.entry(r.pair_label.clone()).or_default() += 1;
            *ind_by_combo.entry(r.protocol_combo.clone()).or_default() += 1;
            *ind_by_borrow.entry(r.borrow_symbol.clone()).or_default() += 1;
            tokio::time::sleep(std::time::Duration::from_millis(160)).await;
            let sq1 = retry_rpc(3, "sec3_leg1", || async {
                quote_leg_at_block(&secondary_provider, leg1, b_addr, i_addr, loan, bid).await
            })
            .await;
            match sq1 {
                Ok(o1) => {
                    tokio::time::sleep(std::time::Duration::from_millis(160)).await;
                    let sq2 = retry_rpc(3, "sec3_leg2", || async {
                        quote_leg_at_block(&secondary_provider, leg2, i_addr, b_addr, o1, bid).await
                    })
                    .await;
                    match sq2 {
                        Ok(o2) => {
                            let matched = o1 == q1 && o2 == q2;
                            if matched {
                                ind_exact += 1;
                            } else {
                                ind_mismatch += 1;
                            }
                            ind_checks.push(IndependentCheck {
                                window_label: wlabel.to_string(),
                                block_number: bnum,
                                block_hash: bhash_str.clone(),
                                pair_label: r.pair_label.clone(),
                                protocol_combo: r.protocol_combo.clone(),
                                borrow_symbol: r.borrow_symbol.clone(),
                                leg1_pool: r.leg1_pool.clone(),
                                leg2_pool: r.leg2_pool.clone(),
                                loan_amount_raw: loan.to_string(),
                                primary_leg1_out: q1.to_string(),
                                primary_leg2_out: q2.to_string(),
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
                            ind_checks.push(IndependentCheck {
                                window_label: wlabel.to_string(),
                                block_number: bnum,
                                block_hash: bhash_str.clone(),
                                pair_label: r.pair_label.clone(),
                                protocol_combo: r.protocol_combo.clone(),
                                borrow_symbol: r.borrow_symbol.clone(),
                                leg1_pool: r.leg1_pool.clone(),
                                leg2_pool: r.leg2_pool.clone(),
                                loan_amount_raw: loan.to_string(),
                                primary_leg1_out: q1.to_string(),
                                primary_leg2_out: q2.to_string(),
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
                    ind_checks.push(IndependentCheck {
                        window_label: wlabel.to_string(),
                        block_number: bnum,
                        block_hash: bhash_str.clone(),
                        pair_label: r.pair_label.clone(),
                        protocol_combo: r.protocol_combo.clone(),
                        borrow_symbol: r.borrow_symbol.clone(),
                        leg1_pool: r.leg1_pool.clone(),
                        leg2_pool: r.leg2_pool.clone(),
                        loan_amount_raw: loan.to_string(),
                        primary_leg1_out: q1.to_string(),
                        primary_leg2_out: q2.to_string(),
                        secondary_leg1_out: None,
                        secondary_leg2_out: None,
                        exact_match_both_legs: false,
                        status: "SECONDARY_RPC_FAILURE".to_string(),
                        error: Some(e.to_string()),
                    });
                }
            }

            if q2 > loan {
                w_pg += 1;
                total_pg += 1;
                let gross = q2 - loan;
                let (gu, g_label) =
                    route_family_gas(&r.leg1_protocol, &r.leg2_protocol, &r.pair_label);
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
                        Ok(raw_env) => retry_rpc(3, "mb3_oracle_l1", || async {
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
                let cf = evaluate_cost_funnel_checked(
                    &r.borrow_symbol,
                    gross,
                    loan,
                    base_fee_opt,
                    gu,
                    bal_fee_opt,
                    l1_opt,
                );
                if cf.cost_complete {
                    w_cc += 1;
                    total_cc += 1;
                }
                if cf.status == "COMPLETE_POSITIVE_NET" {
                    w_pn += 1;
                    total_pn += 1;
                }
                candidates.push(CandidateRecord {
                    window_label: wlabel.to_string(),
                    block_number: bnum,
                    block_hash: bhash_str.clone(),
                    pair_label: r.pair_label.clone(),
                    protocol_combo: r.protocol_combo.clone(),
                    borrow_symbol: r.borrow_symbol.clone(),
                    leg1_pool: r.leg1_pool.clone(),
                    leg2_pool: r.leg2_pool.clone(),
                    loan_amount_raw: loan.to_string(),
                    leg1_out_raw: q1.to_string(),
                    leg2_out_raw: q2.to_string(),
                    gross_spread_raw: gross.to_string(),
                    gas_units_used: gu,
                    gas_source_label: g_label.to_string(),
                    l1_fee_method: "REPRESENTATIVE_SIGNED_EIP1559_ENVELOPE".to_string(),
                    cost_status: cf.status.to_string(),
                    cost_complete: cf.cost_complete,
                    pre_tax_net_0_gwei_raw: cf.pre_tax_net_wei.map(|v| v.to_string()),
                    tax_0_gwei_raw: cf.tax_wei.map(|v| v.to_string()),
                    post_tax_net_0_gwei_raw: cf.post_tax_net_wei.map(|v| v.to_string()),
                    execution_simulated: false,
                });
            }
        }

        window_summaries.push(WindowSummary {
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

    let cost_note = if total_pg == 0 {
        "Cost funnel NOT EXERCISED live (0 positive-gross candidates in this sample); checked arithmetic positive-gross/tax/overflow fixture is verified in unit tests.".to_string()
    } else {
        format!("{total_cc}/{total_pg} positive-gross candidates completed checked cost funnel.")
    };

    let report = MultiBlockEvalV3Report {
        chain_id: BASE_CHAIN_ID,
        registry_source: registry_path.display().to_string(),
        primary_rpc_redacted: redact_url(&primary_rpc),
        secondary_rpc_redacted: redact_url(&secondary_rpc),
        eligible_tokens_count: token_addrs.len(),
        excluded_unverified_tokens,
        total_registry_pools_checked: eligible_pools.len(),
        total_eligible_routes: all_routes.len(),
        distinct_protocol_combos_available: avail_combos_set.into_iter().collect(),
        distinct_protocol_combos_sampled: sampled_combos.into_iter().collect(),
        unavailable_target_combos,
        selection_rule: format!(
            "protocol_first_stratified_one_per_combo_rotating_pair_and_borrow_budget_{routes_per_block}"
        ),
        routes_sampled_per_block: sampled_routes.len(),
        pool_existence_checks_total: total_ex_checks,
        pool_existed_count: total_existed,
        pool_not_yet_deployed_count: total_unborn,
        pool_invalid_bytecode_count: total_invalid_bc,
        pool_existence_rpc_failures: total_ex_fail,
        historical_fee_lookups_total: hist_fee_records.len(),
        historical_fee_ok_count: fee_ok,
        historical_fee_unavailable_count: fee_unavail,
        historical_fee_changes_detected: fee_changed,
        historical_fee_by_protocol: fee_by_proto,
        windows_evaluated: window_summaries,
        total_attempted_quote_pairs: total_att,
        total_successful_quote_pairs: total_ok,
        total_failed_quote_pairs: total_fail,
        total_zero_output_skipped: total_zero,
        total_unavailable_state_skipped: total_unavail,
        positive_gross_candidates_count: total_pg,
        cost_complete_candidates_count: total_cc,
        positive_net_0_gwei_count: total_pn,
        execution_simulated_candidates_count: 0,
        cost_validation_note: cost_note,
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
            "Aerodrome audit fee calls verify historical fee state separately; quote_leg_at_block reads mutable fee internally on-chain at the same blockHash (fee_proven_matching_quote=false until local-quoter parity cross-check is attached).".to_string(),
            "3 separated single-block windows across protocol-stratified sample; not a full 30-day contiguous replay.".to_string(),
            "Does not claim Base arbitrage is unprofitable generally.".to_string(),
        ],
        historical_fee_records: hist_fee_records,
        pool_existence_non_ok: ex_non_ok,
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
        "Phase 0.8.0.2.6.2 complete: combos_sampled={}/{} | pools_existed={}/{} unborn={} inv_bc={} ex_fail={} | aero_fees_ok={}/{} changed={} unavail={} | quotes_ok={}/{} fail={} | ind={} exact={} mismatch={} fail={}",
        report.distinct_protocol_combos_sampled.len(),
        report.distinct_protocol_combos_available.len(),
        report.pool_existed_count,
        report.pool_existence_checks_total,
        report.pool_not_yet_deployed_count,
        report.pool_invalid_bytecode_count,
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

    fn mk_route(pair: &str, combo: &str, borrow: &str) -> EvalRoute {
        EvalRoute {
            borrow_symbol: borrow.to_string(),
            inter_symbol: "OTHER".to_string(),
            pair_label: pair.to_string(),
            protocol_combo: combo.to_string(),
            leg1_pool: "0x1".to_string(),
            leg1_protocol: "P1".to_string(),
            leg2_pool: "0x2".to_string(),
            leg2_protocol: "P2".to_string(),
        }
    }

    #[test]
    fn test_protocol_first_selector_guarantees_every_combo() {
        let routes = vec![
            mk_route("AERO/USDC", "UniswapV2->UniswapV3", "USDC"),
            mk_route("AERO/WETH", "UniswapV2->UniswapV3", "WETH"),
            mk_route("DAI/USDC", "UniswapV2->UniswapV3", "DAI"),
            mk_route("USDC/WETH", "AerodromeCL->UniswapV3", "WETH"),
            mk_route("USDC/WETH", "AerodromeV2->AerodromeCL", "USDC"),
            mk_route("WETH/cbBTC", "UniswapV3->AerodromeV2", "WETH"),
        ];
        let picked = select_protocol_first_routes(&routes, 4);
        let combos: BTreeSet<_> = picked.iter().map(|r| r.protocol_combo.as_str()).collect();
        assert_eq!(combos.len(), 4);
        assert!(combos.contains("AerodromeCL->UniswapV3"));
        assert!(combos.contains("AerodromeV2->AerodromeCL"));
        assert!(combos.contains("UniswapV3->AerodromeV2"));
        assert!(combos.contains("UniswapV2->UniswapV3"));
    }

    #[test]
    fn test_code_existence_strict_states() {
        assert_eq!(
            classify_code_existence_strict(Ok("0x60806040")),
            ("EXISTED", None)
        );
        assert_eq!(
            classify_code_existence_strict(Ok("0x")),
            ("NOT_YET_DEPLOYED", None)
        );
        assert_eq!(
            classify_code_existence_strict(Ok("0x123")).0,
            "INVALID_BYTECODE"
        );
        assert_eq!(
            classify_code_existence_strict(Ok("not_hex")).0,
            "INVALID_BYTECODE"
        );
        assert_eq!(
            classify_code_existence_strict(Err("timeout")).0,
            "RPC_LOOKUP_FAILED"
        );
    }

    #[test]
    fn test_checked_cost_funnel_positive_gross_tax_and_overflow() {
        // Synthetic positive-gross fixture with nonzero Balancer flash fee (5 bps = 5e14).
        let pos = evaluate_cost_funnel_checked(
            "WETH",
            10_000_000_000_000,
            100_000_000_000_000_000, // 0.1 WETH -> 5 bps = 50_000_000_000_000 wei
            Some(5_000_000),
            396_040,
            Some(U256::from(500_000_000_000_000u128)),
            Some(1_200_000_000),
        );
        assert_eq!(pos.status, "COMPLETE_NEGATIVE_NET");
        assert_eq!(pos.flash_fee_wei, Some(50_000_000_000_000));
        assert_eq!(pos.tax_wei, Some(0));

        let big_pos = evaluate_cost_funnel_checked(
            "WETH",
            100_000_000_000_000,
            100_000_000_000_000_000,
            Some(5_000_000),
            396_040,
            Some(U256::ZERO),
            Some(1_200_000_000),
        );
        assert_eq!(big_pos.status, "COMPLETE_POSITIVE_NET");
        assert!(big_pos.tax_wei.unwrap() > 0);
        assert!(big_pos.post_tax_net_wei.unwrap() < big_pos.pre_tax_net_wei.unwrap());

        // Missing inputs fail closed.
        assert_eq!(
            evaluate_cost_funnel_checked("WETH", 10, 100, Some(5), 100, None, Some(1)).status,
            "UNAVAILABLE_MISSING_INPUT"
        );
        assert_eq!(
            evaluate_cost_funnel_checked("USDC", 10, 100, Some(5), 100, Some(U256::ZERO), Some(1))
                .status,
            "UNAVAILABLE_NON_WETH_NO_FX_RATE"
        );

        // Explicit overflow handling (zero silent saturation).
        assert_eq!(
            evaluate_cost_funnel_checked(
                "WETH",
                u128::MAX,
                100,
                Some(u128::MAX),
                10,
                Some(U256::ZERO),
                Some(1)
            )
            .status,
            "OVERFLOW"
        );
    }
}
