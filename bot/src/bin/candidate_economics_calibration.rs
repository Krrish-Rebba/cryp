use alloy::eips::BlockId;
use alloy::primitives::{Address, Bytes, U256};
use alloy::providers::{Provider, ProviderBuilder};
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
const DEFAULT_RPC_URL: &str = "https://base-mainnet.public.blastapi.io";
const BALANCER_V2_VAULT: &str = "0xBA12222222228d8Ba445958a75a0704d566BF2C8";
const WETH_BASE: &str = "0x4200000000000000000000000000000000000006";
const USDC_BASE: &str = "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913";

const UNI_V2_ROUTER: &str = "0x4752ba5DBc23f44D87826276BF6Fd6b1C372aD24";
const UNI_V3_SWAP_ROUTER_02: &str = "0x2626664c2603336E57B271c5C0b26F421741e481";
const UNI_V3_QUOTER_V2: &str = "0x3d4e44Eb1374240CE5F1B871ab261CD16335B76a";
const UNI_V3_FACTORY: &str = "0x33128a8fc17869897dce68ed026d694621f6fdfd";
const AERO_V2_ROUTER: &str = "0xcF77a3Ba9A5CA399B7c97c74d54e5b1Beb874E43";
const AERO_V2_FACTORY: &str = "0x420DD381b31aEf6683db6B902084cB0FFECe40Da";

const SENSITIVITY_GAS_UNITS: &[u64] = &[150_000, 200_000, 250_000, 300_000, 350_000, 450_000];
const WETH_SWEEP_LOANS: &[u128] = &[
    5_000_000_000_000_000,     // 0.005 WETH
    10_000_000_000_000_000,    // 0.01 WETH
    25_000_000_000_000_000,    // 0.025 WETH
    50_000_000_000_000_000,    // 0.05 WETH
    100_000_000_000_000_000,   // 0.1 WETH
    250_000_000_000_000_000,   // 0.25 WETH
    500_000_000_000_000_000,   // 0.5 WETH
    1_000_000_000_000_000_000, // 1.0 WETH
];
const USDC_SWEEP_LOANS: &[u128] = &[
    10_000_000,    // 10 USDC
    25_000_000,    // 25 USDC
    50_000_000,    // 50 USDC
    100_000_000,   // 100 USDC
    250_000_000,   // 250 USDC
    500_000_000,   // 500 USDC
    1_000_000_000, // 1,000 USDC
    2_500_000_000, // 2,500 USDC
];

sol! {
    #[sol(rpc)]
    interface IBalancerVaultCal {
        function getProtocolFeesCollector() external view returns (address);
    }

    #[sol(rpc)]
    interface IProtocolFeesCollectorCal {
        function getFlashLoanFeePercentage() external view returns (uint256);
    }

    #[sol(rpc)]
    interface IUniV3PoolMeta {
        function factory() external view returns (address);
        function fee() external view returns (uint24);
    }

    #[sol(rpc)]
    interface IAeroV2PoolMeta {
        function factory() external view returns (address);
        function stable() external view returns (bool);
    }
}

#[derive(Debug, Deserialize)]
struct InputAuditReport {
    from_block: u64,
    to_block: u64,
    candidates: Vec<InputCandidate>,
}

#[derive(Debug, Deserialize, Clone)]
struct InputCandidate {
    index: usize,
    block_number: u64,
    block_hash: String,
    borrow_asset: String,
    leg1_pool: String,
    leg2_pool: String,
    loan_amount_unit: u128,
    obs_rpc_leg1_out: Option<u128>,
    obs_rpc_leg2_out: Option<u128>,
    obs_leg1_exact_match: bool,
    obs_leg2_exact_match: bool,
    obs_base_fee_per_gas_wei: Option<u128>,
    obs_l1_fee_eth_wei: Option<u128>,
    obs_ref_usdc_per_eth_e6: Option<u128>,
    next_block_number: u64,
    next_parent_hash_ok: bool,
    next_rpc_leg2_out: Option<u128>,
    spread_survived_next_block: bool,
}

#[derive(Debug, Clone, Serialize)]
struct PoolMetaRecord {
    pool: String,
    protocol: String,
    factory: String,
    router: String,
    fee_or_tick_spacing: i32,
    stable: bool,
    evidence: String,
}

#[derive(Debug, Clone, Serialize)]
struct PriorityFeePercentiles {
    sample_count: usize,
    min_wei: Option<u128>,
    p10_wei: Option<u128>,
    p25_wei: Option<u128>,
    p50_wei: Option<u128>,
    p75_wei: Option<u128>,
    p90_wei: Option<u128>,
    max_wei: Option<u128>,
    note: String,
}

#[derive(Debug, Clone, Serialize)]
struct ComparableTxGasSample {
    block_number: u64,
    tx_hash: String,
    to_router: String,
    gas_used: u64,
    effective_gas_price_wei: u128,
    priority_fee_wei: Option<u128>,
    l1_fee_wei: Option<u128>,
    evidence: String,
}

#[derive(Debug, Clone, Serialize)]
struct BlockTelemetryRecord {
    block_number: u64,
    block_hash: String,
    base_fee_per_gas_wei: Option<u128>,
    base_fee_evidence: String,
    balancer_flash_fee_pct_e18: Option<String>,
    balancer_flash_fee_evidence: String,
    tx_count: usize,
    priority_fee_percentiles: PriorityFeePercentiles,
}

#[derive(Debug, Clone, Serialize)]
struct SensitivityCell {
    gas_units: u64,
    priority_fee_label: String,
    priority_fee_wei_per_gas: u128,
    l2_execution_fee_eth_wei: u128,
    l1_data_fee_eth_wei: u128,
    l2_execution_fee_borrow_unit: u128,
    l1_data_fee_borrow_unit: u128,
    flash_fee_borrow_unit: u128,
    gross_spread_borrow_unit: i128,
    pre_tax_net_borrow_unit: i128,
    tax_borrow_unit: u128,
    post_tax_net_borrow_unit: i128,
    profitable_pre_tax: bool,
}

#[derive(Debug, Clone, Serialize)]
struct CandidateCalibrationEntry {
    index: usize,
    block_number: u64,
    block_hash: String,
    borrow_asset: String,
    leg1_pool: String,
    leg1_protocol: String,
    leg2_pool: String,
    leg2_protocol: String,
    loan_amount_unit: u128,
    obs_rpc_leg1_out: Option<u128>,
    obs_rpc_leg2_out: Option<u128>,
    obs_leg1_exact_match: bool,
    obs_leg2_exact_match: bool,
    obs_gross_spread_borrow_unit: Option<i128>,
    next_block_number: u64,
    next_parent_hash_ok: bool,
    next_rpc_leg2_out: Option<u128>,
    spread_survived_next_block: bool,
    actual_calldata_len_bytes: usize,
    actual_calldata_nonzero_bytes: usize,
    actual_calldata_zero_bytes: usize,
    actual_calldata_selector_hex: String,
    actual_calldata_evidence: String,
    actual_calldata_l1_fee_eth_wei: Option<u128>,
    actual_calldata_l1_fee_evidence: String,
    synthetic_452b_l1_fee_eth_wei: Option<u128>,
    l1_fee_delta_actual_minus_synthetic_wei: Option<i128>,
    flash_fee_borrow_unit: Option<u128>,
    flash_fee_evidence: String,
    base_fee_per_gas_wei: Option<u128>,
    base_fee_evidence: String,
    ref_usdc_per_eth_e6: Option<u128>,
    ref_rate_evidence: Option<String>,
    breakeven_gas_units_at_0_gwei: Option<u64>,
    breakeven_gas_units_at_0_001_gwei: Option<u64>,
    any_sensitivity_cell_profitable: bool,
    first_profitable_cell: Option<String>,
    sensitivity_matrix: Vec<SensitivityCell>,
}

#[derive(Debug, Clone, Serialize)]
struct LoanSizeSweepPoint {
    block_number: u64,
    borrow_asset: String,
    leg1_pool: String,
    leg2_pool: String,
    loan_amount_unit: u128,
    rpc_leg1_out: Option<u128>,
    rpc_leg2_out: Option<u128>,
    gross_spread_borrow_unit: Option<i128>,
    calldata_len_bytes: usize,
    l1_fee_eth_wei: Option<u128>,
    flash_fee_borrow_unit: Option<u128>,
    pre_tax_net_at_250k_0_gwei: Option<i128>,
    pre_tax_net_at_300k_0_001_gwei: Option<i128>,
    profitable_at_250k_0_gwei: bool,
    profitable_at_300k_0_001_gwei: bool,
}

#[derive(Debug, Clone, Serialize)]
struct CalibrationReport {
    chain_id: u64,
    from_block: u64,
    to_block: u64,
    input_report_path: String,
    rpc_url_redacted: String,
    local_anvil_fork_available: bool,
    overall_conclusion: String,
    conclusion_rationale: String,
    total_candidates: usize,
    candidates_with_any_profitable_cell: usize,
    candidates_profitable_at_250k_0_gwei: usize,
    candidates_profitable_at_250k_obs_p50: usize,
    candidates_profitable_at_300k_0_001_gwei: usize,
    candidates_profitable_at_200k_0_gwei: usize,
    candidates_profitable_at_150k_0_gwei: usize,
    candidates_with_incomplete_evidence: usize,
    loan_sweep_total_points: usize,
    loan_sweep_profitable_at_250k_0_gwei: usize,
    loan_sweep_profitable_at_300k_0_001_gwei: usize,
    comparable_tx_gas_sample_count: usize,
    comparable_tx_gas_min: Option<u64>,
    comparable_tx_gas_p50: Option<u64>,
    comparable_tx_gas_max: Option<u64>,
    overall_included_tx_priority_fees: PriorityFeePercentiles,
    cost_component_evidence_map: BTreeMap<String, String>,
    limitations: Vec<String>,
    pool_metadata: Vec<PoolMetaRecord>,
    block_telemetry: Vec<BlockTelemetryRecord>,
    comparable_tx_gas_samples: Vec<ComparableTxGasSample>,
    candidates: Vec<CandidateCalibrationEntry>,
    loan_size_sweeps: Vec<LoanSizeSweepPoint>,
}

fn nearest_rank_u128(sorted: &[u128], num: usize, den: usize) -> Option<u128> {
    if sorted.is_empty() {
        return None;
    }
    let idx = ((sorted.len() * num).div_ceil(den))
        .saturating_sub(1)
        .min(sorted.len() - 1);
    Some(sorted[idx])
}

fn compute_priority_percentiles(samples: &mut [u128], note: &str) -> PriorityFeePercentiles {
    samples.sort_unstable();
    PriorityFeePercentiles {
        sample_count: samples.len(),
        min_wei: samples.first().copied(),
        p10_wei: nearest_rank_u128(samples, 10, 100),
        p25_wei: nearest_rank_u128(samples, 25, 100),
        p50_wei: nearest_rank_u128(samples, 50, 100),
        p75_wei: nearest_rank_u128(samples, 75, 100),
        p90_wei: nearest_rank_u128(samples, 90, 100),
        max_wei: samples.last().copied(),
        note: note.to_string(),
    }
}

fn convert_eth_wei_to_borrow_unit(
    eth_wei: u128,
    borrow_asset: &str,
    ref_usdc_per_eth_e6: Option<u128>,
) -> Option<u128> {
    if borrow_asset == "WETH" {
        Some(eth_wei)
    } else {
        let rate = ref_usdc_per_eth_e6?;
        let num = U256::from(eth_wei).checked_mul(U256::from(rate))?;
        let denom = U256::from(1_000_000_000_000_000_000u128);
        let q = num.checked_add(denom - U256::from(1u8))? / denom;
        u128::try_from(q).ok()
    }
}

fn compute_flash_fee_ceil(loan: u128, fee_pct_e18: U256) -> Option<u128> {
    if fee_pct_e18.is_zero() {
        return Some(0);
    }
    let scale = U256::from(1_000_000_000_000_000_000u128);
    let num = U256::from(loan).checked_mul(fee_pct_e18)?;
    let q = num.checked_add(scale - U256::from(1u8))? / scale;
    u128::try_from(q).ok()
}

fn compute_breakeven_gas_units(
    gross_signed: i128,
    flash_fee: u128,
    l1_borrow: u128,
    base_fee_wei: u128,
    prio_wei: u128,
    borrow_asset: &str,
    ref_usdc_per_eth_e6: Option<u128>,
) -> Option<u64> {
    let available = gross_signed
        .saturating_sub(flash_fee as i128)
        .saturating_sub(l1_borrow as i128);
    if available <= 0 {
        return Some(0);
    }
    let eff_gas_price_wei = base_fee_wei.checked_add(prio_wei)?;
    if eff_gas_price_wei == 0 {
        return None;
    }
    let available_eth_wei: u128 = if borrow_asset == "WETH" {
        available as u128
    } else {
        let rate = ref_usdc_per_eth_e6?;
        if rate == 0 {
            return None;
        }
        let num =
            U256::from(available as u128).checked_mul(U256::from(1_000_000_000_000_000_000u128))?;
        u128::try_from(num / U256::from(rate)).ok()?
    };
    Some((available_eth_wei / eff_gas_price_wei).min(u64::MAX as u128) as u64)
}

#[allow(clippy::too_many_arguments)]
fn build_sensitivity_matrix(
    borrow_asset: &str,
    loan: u128,
    rpc_leg2_out: u128,
    base_fee_wei: u128,
    flash_fee_borrow: u128,
    l1_eth_wei: u128,
    ref_usdc_per_eth_e6: Option<u128>,
    priority_scenarios: &[(u128, &str)],
) -> Option<Vec<SensitivityCell>> {
    let gross_signed = (rpc_leg2_out as i128) - (loan as i128);
    let l1_borrow = convert_eth_wei_to_borrow_unit(l1_eth_wei, borrow_asset, ref_usdc_per_eth_e6)?;
    let mut cells = Vec::with_capacity(SENSITIVITY_GAS_UNITS.len() * priority_scenarios.len());
    for &gas_units in SENSITIVITY_GAS_UNITS {
        for &(prio_wei, label) in priority_scenarios {
            let eff_price = base_fee_wei.checked_add(prio_wei)?;
            let l2_eth = eff_price.checked_mul(gas_units as u128)?;
            let l2_borrow =
                convert_eth_wei_to_borrow_unit(l2_eth, borrow_asset, ref_usdc_per_eth_e6)?;
            let total_cost = (flash_fee_borrow as i128)
                .saturating_add(l2_borrow as i128)
                .saturating_add(l1_borrow as i128);
            let pre_tax_net = gross_signed.saturating_sub(total_cost);
            let (tax, post_tax_net) = if pre_tax_net > 0 {
                let (t, net) = compute_post_tax_net_wei(pre_tax_net as u128).ok()?;
                (t, net as i128)
            } else {
                (0, pre_tax_net)
            };
            cells.push(SensitivityCell {
                gas_units,
                priority_fee_label: label.to_string(),
                priority_fee_wei_per_gas: prio_wei,
                l2_execution_fee_eth_wei: l2_eth,
                l1_data_fee_eth_wei: l1_eth_wei,
                l2_execution_fee_borrow_unit: l2_borrow,
                l1_data_fee_borrow_unit: l1_borrow,
                flash_fee_borrow_unit: flash_fee_borrow,
                gross_spread_borrow_unit: gross_signed,
                pre_tax_net_borrow_unit: pre_tax_net,
                tax_borrow_unit: tax,
                post_tax_net_borrow_unit: post_tax_net,
                profitable_pre_tax: pre_tax_net > 0,
            });
        }
    }
    Some(cells)
}

fn parse_hex_u128(v: Option<&serde_json::Value>) -> Option<u128> {
    let s = v?.as_str()?;
    let h = s.strip_prefix("0x")?;
    u128::from_str_radix(h, 16).ok()
}

fn parse_hex_u64(v: Option<&serde_json::Value>) -> Option<u64> {
    let s = v?.as_str()?;
    let h = s.strip_prefix("0x")?;
    u64::from_str_radix(h, 16).ok()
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
            Err(e) => return Err(e).with_context(|| format!("{op} failed after retries")),
        }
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

fn parse_args() -> Result<(String, PathBuf, PathBuf)> {
    let mut rpc_url = std::env::var("RPC_URL").unwrap_or_else(|_| DEFAULT_RPC_URL.to_string());
    let mut input = PathBuf::from("reports/phase_0_8_0_2_3_candidate_economics.json");
    let mut output = PathBuf::from("reports/phase_0_8_0_2_4_candidate_economics_calibration.json");
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--rpc-url" => {
                i += 1;
                rpc_url = args.get(i).context("--rpc-url requires value")?.clone();
            }
            "--input" => {
                i += 1;
                input = PathBuf::from(args.get(i).context("--input requires path")?);
            }
            "--output" => {
                i += 1;
                output = PathBuf::from(args.get(i).context("--output requires path")?);
            }
            other => anyhow::bail!("Unknown arg: {other}"),
        }
        i += 1;
    }
    Ok((rpc_url, input, output))
}

#[tokio::main]
async fn main() -> Result<()> {
    let (rpc_url, input_path, output_path) = parse_args()?;
    let raw = std::fs::read_to_string(&input_path)
        .with_context(|| format!("Failed to read {}", input_path.display()))?;
    let input: InputAuditReport = serde_json::from_str(&raw)?;

    let provider = ProviderBuilder::new().on_http(rpc_url.parse()?);
    let max_retries = 8usize;

    let weth = Address::from_str(WETH_BASE)?;
    let usdc = Address::from_str(USDC_BASE)?;
    let uni_v2_router = Address::from_str(UNI_V2_ROUTER)?;
    let uni_v3_router = Address::from_str(UNI_V3_SWAP_ROUTER_02)?;
    let uni_v3_quoter = Address::from_str(UNI_V3_QUOTER_V2)?;
    let uni_v3_factory = Address::from_str(UNI_V3_FACTORY)?;
    let aero_v2_router = Address::from_str(AERO_V2_ROUTER)?;
    let aero_v2_factory = Address::from_str(AERO_V2_FACTORY)?;
    let oracle_addr = Address::from_str(BASE_GAS_PRICE_ORACLE_ADDRESS)?;
    let oracle = IGasPriceOracleCost::new(oracle_addr, &provider);
    let vault_addr = Address::from_str(BALANCER_V2_VAULT)?;
    let vault = IBalancerVaultCal::new(vault_addr, &provider);

    let router_watchlist: BTreeSet<Address> = [uni_v2_router, uni_v3_router, aero_v2_router]
        .into_iter()
        .collect();

    // 1. Collect unique candidate blocks and unique pools.
    let mut unique_blocks = BTreeSet::new();
    let mut unique_pools = BTreeSet::new();
    let mut block_hashes: HashMap<u64, String> = HashMap::new();
    for c in &input.candidates {
        unique_blocks.insert(c.block_number);
        block_hashes.insert(c.block_number, c.block_hash.clone());
        unique_pools.insert(c.leg1_pool.to_lowercase());
        unique_pools.insert(c.leg2_pool.to_lowercase());
    }

    // 2. Verify exact on-chain pool metadata for each unique pool at input.from_block.
    let mut pool_specs: HashMap<String, (SwapLegSpec, VerifiedSwapLeg, String)> = HashMap::new();
    let mut pool_meta_records = Vec::new();
    let meta_bid = BlockId::number(input.from_block);
    for pool_str in &unique_pools {
        let paddr = Address::from_str(pool_str)?;
        // Try UniV3 first, then AeroV2.
        let v3 = IUniV3PoolMeta::new(paddr, &provider);
        let v3_fac = retry_rpc(max_retries, "pool_v3_factory", || async {
            Ok(v3.factory().block(meta_bid).call().await?._0)
        })
        .await;
        if let Ok(fac) = v3_fac {
            if fac == uni_v3_factory {
                let fee_u24 = retry_rpc(max_retries, "pool_v3_fee", || async {
                    Ok(v3.fee().block(meta_bid).call().await?._0)
                })
                .await?;
                let fee_i32: i32 = fee_u24.to::<u32>() as i32;
                let spec = SwapLegSpec {
                    kind: DexKind::UniswapV3,
                    router: uni_v3_router,
                    factory: uni_v3_factory,
                    fee_or_tick_spacing: fee_i32,
                    stable: false,
                };
                let vleg = VerifiedSwapLeg {
                    pool: paddr,
                    protocol: PoolProtocol::UniswapV3,
                    router_or_quoter: uni_v3_quoter,
                    factory: uni_v3_factory,
                    fee_or_tick_spacing: fee_i32,
                    stable: false,
                };
                pool_meta_records.push(PoolMetaRecord {
                    pool: pool_str.clone(),
                    protocol: "UniswapV3".to_string(),
                    factory: format!("{uni_v3_factory:?}"),
                    router: format!("{uni_v3_router:?}"),
                    fee_or_tick_spacing: fee_i32,
                    stable: false,
                    evidence: "HISTORICALLY_RECONSTRUCTED_ONCHAIN_CALL".to_string(),
                });
                pool_specs.insert(pool_str.clone(), (spec, vleg, "UniswapV3".to_string()));
                continue;
            }
        }
        let aero = IAeroV2PoolMeta::new(paddr, &provider);
        let fac = retry_rpc(max_retries, "pool_aero_factory", || async {
            Ok(aero.factory().block(meta_bid).call().await?._0)
        })
        .await?;
        anyhow::ensure!(
            fac == aero_v2_factory,
            "Pool {pool_str} factory {fac:?} does not match expected UniV3 or AeroV2 factory"
        );
        let stable = retry_rpc(max_retries, "pool_aero_stable", || async {
            Ok(aero.stable().block(meta_bid).call().await?._0)
        })
        .await?;
        let spec = SwapLegSpec {
            kind: DexKind::AerodromeV2,
            router: aero_v2_router,
            factory: aero_v2_factory,
            fee_or_tick_spacing: 0,
            stable,
        };
        let vleg = VerifiedSwapLeg {
            pool: paddr,
            protocol: PoolProtocol::AerodromeV2,
            router_or_quoter: aero_v2_router,
            factory: aero_v2_factory,
            fee_or_tick_spacing: 0,
            stable,
        };
        pool_meta_records.push(PoolMetaRecord {
            pool: pool_str.clone(),
            protocol: "AerodromeV2".to_string(),
            factory: format!("{aero_v2_factory:?}"),
            router: format!("{aero_v2_router:?}"),
            fee_or_tick_spacing: 0,
            stable,
            evidence: "HISTORICALLY_RECONSTRUCTED_ONCHAIN_CALL".to_string(),
        });
        pool_specs.insert(pool_str.clone(), (spec, vleg, "AerodromeV2".to_string()));
    }

    // 3. Fetch full block telemetry, included-tx priority fees, comparable router gas receipts,
    //    and Balancer flash-loan fee across all unique candidate blocks.
    let mut all_priority_samples: Vec<u128> = Vec::new();
    let mut block_telemetry = Vec::new();
    let mut block_bal_fee_pct: HashMap<u64, Option<U256>> = HashMap::new();
    let mut block_base_fee: HashMap<u64, Option<u128>> = HashMap::new();
    let mut comparable_gas_samples = Vec::new();

    for &bnum in &unique_blocks {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let blk_tag = format!("0x{bnum:x}");
        let blk_json: serde_json::Value = retry_rpc(max_retries, "get_full_block_raw", || async {
            let v: serde_json::Value = provider
                .raw_request("eth_getBlockByNumber".into(), (blk_tag.clone(), true))
                .await?;
            if v.is_null() {
                anyhow::bail!("block {bnum} returned null");
            }
            Ok(v)
        })
        .await?;
        let blk_hash_str = blk_json
            .get("hash")
            .and_then(|v| v.as_str())
            .context("block hash missing")?
            .to_string();
        let blk_hash: alloy::primitives::B256 = blk_hash_str.parse()?;
        let base_fee_opt = parse_hex_u128(blk_json.get("baseFeePerGas"));
        block_base_fee.insert(bnum, base_fee_opt);

        let mut blk_prio_samples = Vec::new();
        let mut router_txs_in_block: Vec<(alloy::primitives::B256, Address)> = Vec::new();
        let mut tx_count = 0usize;
        if let Some(txs) = blk_json.get("transactions").and_then(|v| v.as_array()) {
            tx_count = txs.len();
            for tx in txs {
                let tx_type = tx.get("type").and_then(|v| v.as_str()).unwrap_or("0x0");
                // Skip OP-Stack system deposit txs (type 0x7e) when sampling user priority fees.
                if tx_type == "0x7e" {
                    continue;
                }
                let gas_price_opt = parse_hex_u128(tx.get("gasPrice"));
                let max_fee_opt = parse_hex_u128(tx.get("maxFeePerGas"));
                let max_prio_opt = parse_hex_u128(tx.get("maxPriorityFeePerGas"));
                if let Some(bf) = base_fee_opt {
                    let prio_opt = if let Some(gp) = gas_price_opt {
                        gp.checked_sub(bf)
                    } else if let (Some(mf), Some(mp)) = (max_fee_opt, max_prio_opt) {
                        mf.checked_sub(bf).map(|cap| cap.min(mp))
                    } else {
                        None
                    };
                    if let Some(prio) = prio_opt {
                        blk_prio_samples.push(prio);
                        all_priority_samples.push(prio);
                    }
                }
                if let Some(to_str) = tx.get("to").and_then(|v| v.as_str()) {
                    if let Ok(to) = Address::from_str(to_str) {
                        if router_watchlist.contains(&to) && router_txs_in_block.len() < 3 {
                            if let Some(h_str) = tx.get("hash").and_then(|v| v.as_str()) {
                                if let Ok(h) = alloy::primitives::B256::from_str(h_str) {
                                    router_txs_in_block.push((h, to));
                                }
                            }
                        }
                    }
                }
            }
        }

        // Fetch receipts for up to 3 comparable DEX router transactions in this block (bounded).
        for (txh, to_addr) in router_txs_in_block {
            if comparable_gas_samples.len() >= 20 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let txh_str = format!("{txh:?}");
            if let Ok(rcpt_json) = retry_rpc(max_retries, "get_tx_receipt_raw", || async {
                let v: serde_json::Value = provider
                    .raw_request("eth_getTransactionReceipt".into(), (txh_str.clone(),))
                    .await?;
                if v.is_null() {
                    anyhow::bail!("receipt {txh_str} null");
                }
                Ok(v)
            })
            .await
            {
                let Some(gas_used) = parse_hex_u64(rcpt_json.get("gasUsed")) else {
                    continue;
                };
                let eff = parse_hex_u128(rcpt_json.get("effectiveGasPrice")).unwrap_or(0);
                let prio = base_fee_opt.and_then(|bf| eff.checked_sub(bf));
                let l1_fee = parse_hex_u128(rcpt_json.get("l1Fee"));
                comparable_gas_samples.push(ComparableTxGasSample {
                    block_number: bnum,
                    tx_hash: txh_str,
                    to_router: format!("{to_addr:?}"),
                    gas_used,
                    effective_gas_price_wei: eff,
                    priority_fee_wei: prio,
                    l1_fee_wei: l1_fee,
                    evidence: "MEASURED_ONCHAIN_RECEIPT".to_string(),
                });
            }
        }

        let bid = BlockId::Hash(blk_hash.into());
        let bal_fee_opt = match retry_rpc(max_retries, "bal_collector", || async {
            Ok(vault.getProtocolFeesCollector().block(bid).call().await?._0)
        })
        .await
        {
            Ok(col_addr) => {
                let col = IProtocolFeesCollectorCal::new(col_addr, &provider);
                retry_rpc(max_retries, "bal_fee_pct", || async {
                    Ok(col.getFlashLoanFeePercentage().block(bid).call().await?._0)
                })
                .await
                .ok()
            }
            Err(_) => None,
        };
        block_bal_fee_pct.insert(bnum, bal_fee_opt);

        let pcts = compute_priority_percentiles(
            &mut blk_prio_samples,
            "Included non-deposit tx (effective/gasPrice or min(maxPriorityFeePerGas, maxFeePerGas-baseFee)) in this block",
        );
        block_telemetry.push(BlockTelemetryRecord {
            block_number: bnum,
            block_hash: blk_hash_str,
            base_fee_per_gas_wei: base_fee_opt,
            base_fee_evidence: if base_fee_opt.is_some() {
                "MEASURED_BLOCK_HEADER".to_string()
            } else {
                "UNKNOWN".to_string()
            },
            balancer_flash_fee_pct_e18: bal_fee_opt.map(|v| v.to_string()),
            balancer_flash_fee_evidence: if bal_fee_opt.is_some() {
                "HISTORICALLY_RECONSTRUCTED_ONCHAIN_CALL".to_string()
            } else {
                "UNKNOWN".to_string()
            },
            tx_count,
            priority_fee_percentiles: pcts,
        });
    }

    let overall_prio_pcts = compute_priority_percentiles(
        &mut all_priority_samples,
        "Observed included transactions across all 12 candidate blocks; descriptive of block traffic, not guaranteed winning arb tips.",
    );

    let obs_p25 = overall_prio_pcts.p25_wei.unwrap_or(0);
    let obs_p50 = overall_prio_pcts.p50_wei.unwrap_or(0);
    let obs_p75 = overall_prio_pcts.p75_wei.unwrap_or(0);
    let priority_scenarios: Vec<(u128, &str)> = vec![
        (0, "0_gwei_base_fee_only"),
        (obs_p25, "observed_p25"),
        (obs_p50, "observed_p50"),
        (1_000_000, "0.001_gwei_low"),
        (obs_p75, "observed_p75"),
        (10_000_000, "0.01_gwei_moderate"),
        (50_000_000, "0.05_gwei_competitive"),
    ];

    // 4. Calibrate all 21 candidates with ACTUAL encoded executeArbitrageMulti calldata.
    let mut calibrated_candidates = Vec::with_capacity(input.candidates.len());
    let mut l1_actual_cache: HashMap<(u64, Bytes), Option<u128>> = HashMap::new();
    let mut any_profitable_count = 0usize;
    let mut prof_250k_0 = 0usize;
    let mut prof_250k_p50 = 0usize;
    let mut prof_300k_001 = 0usize;
    let mut prof_200k_0 = 0usize;
    let mut prof_150k_0 = 0usize;
    let mut incomplete_count = 0usize;

    for c in &input.candidates {
        let l1_key = c.leg1_pool.to_lowercase();
        let l2_key = c.leg2_pool.to_lowercase();
        let (leg1_spec, _leg1_vleg, leg1_proto) = &pool_specs[&l1_key];
        let (leg2_spec, _leg2_vleg, leg2_proto) = &pool_specs[&l2_key];
        let (borrow_tok, inter_tok) = if c.borrow_asset == "WETH" {
            (weth, usdc)
        } else {
            (usdc, weth)
        };
        let bhash: alloy::primitives::B256 = c.block_hash.parse()?;
        let bid = BlockId::Hash(bhash.into());
        let bal_fee_pct = block_bal_fee_pct.get(&c.block_number).copied().flatten();
        let flash_fee_borrow =
            bal_fee_pct.and_then(|pct| compute_flash_fee_ceil(c.loan_amount_unit, pct));
        let base_fee = block_base_fee
            .get(&c.block_number)
            .copied()
            .flatten()
            .or(c.obs_base_fee_per_gas_wei);

        // Encode ACTUAL executable executeArbitrageMulti calldata (minOnChainProfit = 1 wei post-flash-fee).
        let actual_cd = encode_execute_arbitrage_multi(
            borrow_tok,
            c.loan_amount_unit,
            *leg1_spec,
            *leg2_spec,
            inter_tok,
            U256::from(1u8),
        )?;
        let cd_len = actual_cd.len();
        let cd_nonzero = actual_cd.iter().filter(|&&b| b != 0).count();
        let cd_zero = cd_len - cd_nonzero;
        let selector_hex = format!("0x{}", alloy::hex::encode(&actual_cd[..4.min(cd_len)]));

        let cache_key = (c.block_number, actual_cd.clone());
        let actual_l1_fee = if let Some(&cached) = l1_actual_cache.get(&cache_key) {
            cached
        } else {
            tokio::time::sleep(std::time::Duration::from_millis(180)).await;
            let res = retry_rpc(max_retries, "oracle_get_l1_fee_actual_cd", || async {
                Ok(oracle
                    .getL1Fee(actual_cd.clone())
                    .block(bid)
                    .call()
                    .await?
                    ._0)
            })
            .await
            .ok()
            .and_then(|v| u128::try_from(v).ok());
            l1_actual_cache.insert(cache_key, res);
            res
        };
        let l1_delta = match (actual_l1_fee, c.obs_l1_fee_eth_wei) {
            (Some(a), Some(s)) => Some((a as i128) - (s as i128)),
            _ => None,
        };

        let gross_opt = c
            .obs_rpc_leg2_out
            .map(|o2| (o2 as i128) - (c.loan_amount_unit as i128));

        let (matrix, be_0, be_001) = match (
            c.obs_rpc_leg2_out,
            base_fee,
            flash_fee_borrow,
            actual_l1_fee,
        ) {
            (Some(o2), Some(bf), Some(ff), Some(l1_eth)) => {
                let m = build_sensitivity_matrix(
                    &c.borrow_asset,
                    c.loan_amount_unit,
                    o2,
                    bf,
                    ff,
                    l1_eth,
                    c.obs_ref_usdc_per_eth_e6,
                    &priority_scenarios,
                );
                let l1_borrow = convert_eth_wei_to_borrow_unit(
                    l1_eth,
                    &c.borrow_asset,
                    c.obs_ref_usdc_per_eth_e6,
                );
                let gross = (o2 as i128) - (c.loan_amount_unit as i128);
                let b0 = l1_borrow.and_then(|lb| {
                    compute_breakeven_gas_units(
                        gross,
                        ff,
                        lb,
                        bf,
                        0,
                        &c.borrow_asset,
                        c.obs_ref_usdc_per_eth_e6,
                    )
                });
                let b001 = l1_borrow.and_then(|lb| {
                    compute_breakeven_gas_units(
                        gross,
                        ff,
                        lb,
                        bf,
                        1_000_000,
                        &c.borrow_asset,
                        c.obs_ref_usdc_per_eth_e6,
                    )
                });
                (m.unwrap_or_default(), b0, b001)
            }
            _ => (Vec::new(), None, None),
        };

        if matrix.is_empty() {
            incomplete_count += 1;
        }
        let first_prof = matrix
            .iter()
            .find(|cell| cell.profitable_pre_tax)
            .map(|cell| format!("gas={} prio={}", cell.gas_units, cell.priority_fee_label));
        let any_prof = first_prof.is_some();
        if any_prof {
            any_profitable_count += 1;
        }
        if matrix.iter().any(|x| {
            x.gas_units == 250_000
                && x.priority_fee_label == "0_gwei_base_fee_only"
                && x.profitable_pre_tax
        }) {
            prof_250k_0 += 1;
        }
        if matrix.iter().any(|x| {
            x.gas_units == 250_000 && x.priority_fee_label == "observed_p50" && x.profitable_pre_tax
        }) {
            prof_250k_p50 += 1;
        }
        if matrix.iter().any(|x| {
            x.gas_units == 300_000
                && x.priority_fee_label == "0.001_gwei_low"
                && x.profitable_pre_tax
        }) {
            prof_300k_001 += 1;
        }
        if matrix.iter().any(|x| {
            x.gas_units == 200_000
                && x.priority_fee_label == "0_gwei_base_fee_only"
                && x.profitable_pre_tax
        }) {
            prof_200k_0 += 1;
        }
        if matrix.iter().any(|x| {
            x.gas_units == 150_000
                && x.priority_fee_label == "0_gwei_base_fee_only"
                && x.profitable_pre_tax
        }) {
            prof_150k_0 += 1;
        }

        calibrated_candidates.push(CandidateCalibrationEntry {
            index: c.index,
            block_number: c.block_number,
            block_hash: c.block_hash.clone(),
            borrow_asset: c.borrow_asset.clone(),
            leg1_pool: c.leg1_pool.clone(),
            leg1_protocol: leg1_proto.clone(),
            leg2_pool: c.leg2_pool.clone(),
            leg2_protocol: leg2_proto.clone(),
            loan_amount_unit: c.loan_amount_unit,
            obs_rpc_leg1_out: c.obs_rpc_leg1_out,
            obs_rpc_leg2_out: c.obs_rpc_leg2_out,
            obs_leg1_exact_match: c.obs_leg1_exact_match,
            obs_leg2_exact_match: c.obs_leg2_exact_match,
            obs_gross_spread_borrow_unit: gross_opt,
            next_block_number: c.next_block_number,
            next_parent_hash_ok: c.next_parent_hash_ok,
            next_rpc_leg2_out: c.next_rpc_leg2_out,
            spread_survived_next_block: c.spread_survived_next_block,
            actual_calldata_len_bytes: cd_len,
            actual_calldata_nonzero_bytes: cd_nonzero,
            actual_calldata_zero_bytes: cd_zero,
            actual_calldata_selector_hex: selector_hex,
            actual_calldata_evidence: "HISTORICALLY_RECONSTRUCTED_EXECUTE_ARB_MULTI_CALLDATA"
                .to_string(),
            actual_calldata_l1_fee_eth_wei: actual_l1_fee,
            actual_calldata_l1_fee_evidence: if actual_l1_fee.is_some() {
                "ESTIMATED_ORACLE_ACTUAL_ENCODED_CALLDATA_ONLY".to_string()
            } else {
                "UNKNOWN".to_string()
            },
            synthetic_452b_l1_fee_eth_wei: c.obs_l1_fee_eth_wei,
            l1_fee_delta_actual_minus_synthetic_wei: l1_delta,
            flash_fee_borrow_unit: flash_fee_borrow,
            flash_fee_evidence: if flash_fee_borrow.is_some() {
                "HISTORICALLY_RECONSTRUCTED_ONCHAIN_CALL".to_string()
            } else {
                "UNKNOWN".to_string()
            },
            base_fee_per_gas_wei: base_fee,
            base_fee_evidence: if base_fee.is_some() {
                "MEASURED_BLOCK_HEADER".to_string()
            } else {
                "UNKNOWN".to_string()
            },
            ref_usdc_per_eth_e6: c.obs_ref_usdc_per_eth_e6,
            ref_rate_evidence: c
                .obs_ref_usdc_per_eth_e6
                .map(|_| "HISTORICALLY_RECONSTRUCTED_MEDIAN_POOL_QUOTE".to_string()),
            breakeven_gas_units_at_0_gwei: be_0,
            breakeven_gas_units_at_0_001_gwei: be_001,
            any_sensitivity_cell_profitable: any_prof,
            first_profitable_cell: first_prof,
            sensitivity_matrix: matrix,
        });
    }

    // 5. Loan-size sensitivity sweep on the best observation block for each of the 4 unique routes
    //    (re-quoting BOTH legs on-chain at exact historical blockHash — NO linearity assumption).
    let mut best_by_route: BTreeMap<(String, String, String), &InputCandidate> = BTreeMap::new();
    for c in &input.candidates {
        let key = (
            c.borrow_asset.clone(),
            c.leg1_pool.to_lowercase(),
            c.leg2_pool.to_lowercase(),
        );
        let gross = c
            .obs_rpc_leg2_out
            .map(|o2| (o2 as i128) - (c.loan_amount_unit as i128))
            .unwrap_or(i128::MIN);
        let replace = best_by_route
            .get(&key)
            .map(|prev| {
                let pg = prev
                    .obs_rpc_leg2_out
                    .map(|o2| (o2 as i128) - (prev.loan_amount_unit as i128))
                    .unwrap_or(i128::MIN);
                gross > pg
            })
            .unwrap_or(true);
        if replace {
            best_by_route.insert(key, c);
        }
    }

    let mut loan_size_sweeps = Vec::new();
    let mut sweep_prof_250k_0 = 0usize;
    let mut sweep_prof_300k_001 = 0usize;
    for ((borrow_asset, l1_key, l2_key), c) in best_by_route {
        let (leg1_spec, leg1_vleg, _) = &pool_specs[&l1_key];
        let (leg2_spec, leg2_vleg, _) = &pool_specs[&l2_key];
        let (borrow_tok, inter_tok) = if borrow_asset == "WETH" {
            (weth, usdc)
        } else {
            (usdc, weth)
        };
        let bhash: alloy::primitives::B256 = c.block_hash.parse()?;
        let bid = BlockId::Hash(bhash.into());
        let base_fee = block_base_fee
            .get(&c.block_number)
            .copied()
            .flatten()
            .or(c.obs_base_fee_per_gas_wei);
        let bal_fee_pct = block_bal_fee_pct.get(&c.block_number).copied().flatten();
        let loans = if borrow_asset == "WETH" {
            WETH_SWEEP_LOANS
        } else {
            USDC_SWEEP_LOANS
        };

        for &loan in loans {
            tokio::time::sleep(std::time::Duration::from_millis(180)).await;
            let q1 = retry_rpc(max_retries, "sweep_leg1", || async {
                quote_leg_at_block(&provider, leg1_vleg, borrow_tok, inter_tok, loan, bid).await
            })
            .await
            .ok();
            let q2 = match q1 {
                Some(o1) => {
                    tokio::time::sleep(std::time::Duration::from_millis(180)).await;
                    retry_rpc(max_retries, "sweep_leg2", || async {
                        quote_leg_at_block(&provider, leg2_vleg, inter_tok, borrow_tok, o1, bid)
                            .await
                    })
                    .await
                    .ok()
                }
                None => None,
            };
            let actual_cd = encode_execute_arbitrage_multi(
                borrow_tok,
                loan,
                *leg1_spec,
                *leg2_spec,
                inter_tok,
                U256::from(1u8),
            )?;
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            let l1_eth = retry_rpc(max_retries, "sweep_l1_fee", || async {
                Ok(oracle
                    .getL1Fee(actual_cd.clone())
                    .block(bid)
                    .call()
                    .await?
                    ._0)
            })
            .await
            .ok()
            .and_then(|v| u128::try_from(v).ok());
            let ff = bal_fee_pct.and_then(|p| compute_flash_fee_ceil(loan, p));
            let gross = q2.map(|o2| (o2 as i128) - (loan as i128));

            let net_250k_0 = match (gross, base_fee, ff, l1_eth) {
                (Some(g), Some(bf), Some(f), Some(l1)) => {
                    let l2_b = convert_eth_wei_to_borrow_unit(
                        bf.saturating_mul(250_000),
                        &borrow_asset,
                        c.obs_ref_usdc_per_eth_e6,
                    );
                    let l1_b = convert_eth_wei_to_borrow_unit(
                        l1,
                        &borrow_asset,
                        c.obs_ref_usdc_per_eth_e6,
                    );
                    match (l2_b, l1_b) {
                        (Some(l2b), Some(l1b)) => Some(
                            g.saturating_sub(f as i128)
                                .saturating_sub(l2b as i128)
                                .saturating_sub(l1b as i128),
                        ),
                        _ => None,
                    }
                }
                _ => None,
            };
            let net_300k_001 = match (gross, base_fee, ff, l1_eth) {
                (Some(g), Some(bf), Some(f), Some(l1)) => {
                    let l2_b = convert_eth_wei_to_borrow_unit(
                        bf.saturating_add(1_000_000).saturating_mul(300_000),
                        &borrow_asset,
                        c.obs_ref_usdc_per_eth_e6,
                    );
                    let l1_b = convert_eth_wei_to_borrow_unit(
                        l1,
                        &borrow_asset,
                        c.obs_ref_usdc_per_eth_e6,
                    );
                    match (l2_b, l1_b) {
                        (Some(l2b), Some(l1b)) => Some(
                            g.saturating_sub(f as i128)
                                .saturating_sub(l2b as i128)
                                .saturating_sub(l1b as i128),
                        ),
                        _ => None,
                    }
                }
                _ => None,
            };
            let p250 = net_250k_0.map(|v| v > 0).unwrap_or(false);
            let p300 = net_300k_001.map(|v| v > 0).unwrap_or(false);
            if p250 {
                sweep_prof_250k_0 += 1;
            }
            if p300 {
                sweep_prof_300k_001 += 1;
            }
            loan_size_sweeps.push(LoanSizeSweepPoint {
                block_number: c.block_number,
                borrow_asset: borrow_asset.clone(),
                leg1_pool: c.leg1_pool.clone(),
                leg2_pool: c.leg2_pool.clone(),
                loan_amount_unit: loan,
                rpc_leg1_out: q1,
                rpc_leg2_out: q2,
                gross_spread_borrow_unit: gross,
                calldata_len_bytes: actual_cd.len(),
                l1_fee_eth_wei: l1_eth,
                flash_fee_borrow_unit: ff,
                pre_tax_net_at_250k_0_gwei: net_250k_0,
                pre_tax_net_at_300k_0_001_gwei: net_300k_001,
                profitable_at_250k_0_gwei: p250,
                profitable_at_300k_0_001_gwei: p300,
            });
        }
    }

    let mut gas_sorted: Vec<u64> = comparable_gas_samples.iter().map(|s| s.gas_used).collect();
    gas_sorted.sort_unstable();
    let gas_min = gas_sorted.first().copied();
    let gas_p50 = if gas_sorted.is_empty() {
        None
    } else {
        Some(gas_sorted[gas_sorted.len() / 2])
    };
    let gas_max = gas_sorted.last().copied();

    let (overall_conclusion, conclusion_rationale) = if incomplete_count > 0 {
        (
            "INCONCLUSIVE_MISSING_EVIDENCE".to_string(),
            format!(
                "{incomplete_count}/{} candidates had incomplete cost evidence.",
                calibrated_candidates.len()
            ),
        )
    } else if any_profitable_count == 0 && sweep_prof_250k_0 == 0 && sweep_prof_300k_001 == 0 {
        (
            "ROBUST_NEGATIVE_ACROSS_REALISTIC_ASSUMPTIONS".to_string(),
            "Zero of the 21 candidates turned positive in any tested gas (150k..=450k) x priority-fee (0 gwei..=0.05 gwei) cell using actual encoded executeArbitrageMulti calldata, and zero loan-size sweep points turned positive after fixed costs.".to_string(),
        )
    } else {
        (
            "SENSITIVE_TO_GAS_OR_CALLDATA_ASSUMPTIONS".to_string(),
            format!(
                "{any_profitable_count}/{} candidates turned positive in at least one aggressive gas/priority-fee cell (250k@0gwei={prof_250k_0}, 200k@0gwei={prof_200k_0}, 150k@0gwei={prof_150k_0}, 250k@obs_p50={prof_250k_p50}, 300k@0.001gwei={prof_300k_001}); loan-size sweep positive: 250k@0gwei={sweep_prof_250k_0}, 300k@0.001gwei={sweep_prof_300k_001}. Note: a positive sensitivity cell does NOT establish realizable profitability.",
                calibrated_candidates.len()
            ),
        )
    };

    let mut evidence_map = BTreeMap::new();
    evidence_map.insert(
        "quote_parity_obs_and_next".to_string(),
        "MEASURED_ONCHAIN_RPC_QUOTES".to_string(),
    );
    evidence_map.insert(
        "base_fee_per_gas".to_string(),
        "MEASURED_BLOCK_HEADER".to_string(),
    );
    evidence_map.insert(
        "priority_fee_distribution".to_string(),
        "MEASURED_INCLUDED_TX_PRIORITY_FEE".to_string(),
    );
    evidence_map.insert(
        "comparable_tx_gas_used".to_string(),
        "MEASURED_ONCHAIN_RECEIPT".to_string(),
    );
    evidence_map.insert(
        "balancer_flash_loan_fee".to_string(),
        "HISTORICALLY_RECONSTRUCTED_ONCHAIN_CALL".to_string(),
    );
    evidence_map.insert(
        "execute_arb_multi_calldata".to_string(),
        "HISTORICALLY_RECONSTRUCTED_ACTUAL_ABI_ENCODING".to_string(),
    );
    evidence_map.insert(
        "base_l1_data_fee".to_string(),
        "ESTIMATED_ORACLE_ACTUAL_ENCODED_CALLDATA_ONLY".to_string(),
    );
    evidence_map.insert(
        "candidate_execution_gas_units".to_string(),
        "SCENARIO_ASSUMPTION_SENSITIVITY_GRID (150k..=450k)".to_string(),
    );
    evidence_map.insert(
        "tax_31_2_pct".to_string(),
        "CONFIGURED_CONSERVATIVE_ASSUMPTION".to_string(),
    );

    let report = CalibrationReport {
        chain_id: BASE_CHAIN_ID,
        from_block: input.from_block,
        to_block: input.to_block,
        input_report_path: input_path.display().to_string(),
        rpc_url_redacted: redact_url(&rpc_url),
        local_anvil_fork_available: false,
        overall_conclusion,
        conclusion_rationale,
        total_candidates: calibrated_candidates.len(),
        candidates_with_any_profitable_cell: any_profitable_count,
        candidates_profitable_at_250k_0_gwei: prof_250k_0,
        candidates_profitable_at_250k_obs_p50: prof_250k_p50,
        candidates_profitable_at_300k_0_001_gwei: prof_300k_001,
        candidates_profitable_at_200k_0_gwei: prof_200k_0,
        candidates_profitable_at_150k_0_gwei: prof_150k_0,
        candidates_with_incomplete_evidence: incomplete_count,
        loan_sweep_total_points: loan_size_sweeps.len(),
        loan_sweep_profitable_at_250k_0_gwei: sweep_prof_250k_0,
        loan_sweep_profitable_at_300k_0_001_gwei: sweep_prof_300k_001,
        comparable_tx_gas_sample_count: comparable_gas_samples.len(),
        comparable_tx_gas_min: gas_min,
        comparable_tx_gas_p50: gas_p50,
        comparable_tx_gas_max: gas_max,
        overall_included_tx_priority_fees: overall_prio_pcts,
        cost_component_evidence_map: evidence_map,
        limitations: vec![
            "Local Foundry anvil fork is not installed in this environment; exact EVM gas simulation of FlashArbExecutor.executeArbitrageMulti was replaced by measured comparable DEX router tx receipts plus a 150k..=450k gas sensitivity grid.".to_string(),
            "Base GasPriceOracle.getL1Fee was evaluated on actual ABI-encoded executeArbitrageMulti calldata (calldata-only), excluding the ~110-byte RLP/signature envelope of a signed transaction; true signed-tx L1 fees are slightly higher.".to_string(),
            "Observed included-transaction priority fees describe general block traffic in the 12 candidate blocks and do not establish the priority fee needed to win an arbitrage auction.".to_string(),
            "Loan-size sweeps cover the 4 unique routes at their best observation blocks in this 500-block window only; they do not generalize across the entire Base DEX market.".to_string(),
            "A positive sensitivity cell (especially at 0 gwei priority fee or extreme low gas) is NOT evidence of realizable profitability.".to_string(),
        ],
        pool_metadata: pool_meta_records,
        block_telemetry,
        comparable_tx_gas_samples: comparable_gas_samples,
        candidates: calibrated_candidates,
        loan_size_sweeps,
    };

    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(&output_path, serde_json::to_string_pretty(&report)?)?;
    println!(
        "Calibration complete: {} | any_prof={}/{} | 150k@0={} 200k@0={} 250k@0={} 250k@p50={} 300k@0.001={} | sweep_prof_250k@0={}/{} | comp_gas_p50={:?} (n={})",
        report.overall_conclusion,
        report.candidates_with_any_profitable_cell,
        report.total_candidates,
        report.candidates_profitable_at_150k_0_gwei,
        report.candidates_profitable_at_200k_0_gwei,
        report.candidates_profitable_at_250k_0_gwei,
        report.candidates_profitable_at_250k_obs_p50,
        report.candidates_profitable_at_300k_0_001_gwei,
        report.loan_sweep_profitable_at_250k_0_gwei,
        report.loan_sweep_total_points,
        report.comparable_tx_gas_p50,
        report.comparable_tx_gas_sample_count,
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_actual_calldata_encoding_and_sensitivity_matrix() {
        let leg1 = SwapLegSpec {
            kind: DexKind::UniswapV3,
            router: Address::from_str(UNI_V3_SWAP_ROUTER_02).unwrap(),
            factory: Address::from_str(UNI_V3_FACTORY).unwrap(),
            fee_or_tick_spacing: 500,
            stable: false,
        };
        let leg2 = SwapLegSpec {
            kind: DexKind::AerodromeV2,
            router: Address::from_str(AERO_V2_ROUTER).unwrap(),
            factory: Address::from_str(AERO_V2_FACTORY).unwrap(),
            fee_or_tick_spacing: 0,
            stable: false,
        };
        let cd = encode_execute_arbitrage_multi(
            Address::from_str(WETH_BASE).unwrap(),
            50_000_000_000_000_000,
            leg1,
            leg2,
            Address::from_str(USDC_BASE).unwrap(),
            U256::from(1u8),
        )
        .unwrap();
        assert_eq!(cd.len(), 452);

        let prio = &[(0, "0_gwei_base_fee_only"), (1_000_000, "0.001_gwei_low")];
        // Best WETH candidate values from Phase 0.8.0.2.3
        let gross_out = 50_000_000_000_000_000 + 1_224_054_526_163;
        let matrix = build_sensitivity_matrix(
            "WETH",
            50_000_000_000_000_000,
            gross_out,
            5_000_000,
            0,
            455_276_688,
            None,
            prio,
        )
        .unwrap();
        assert_eq!(matrix.len(), 12);
        // At 150k gas & 0 gwei: L2=750e9 + L1=0.455e9 < 1224e9 -> profitable pre-tax!
        assert!(matrix[0].profitable_pre_tax);
        assert!(matrix[0].tax_borrow_unit > 0);
        // At 250k gas & 0 gwei: L2=1250e9 > 1224e9 -> negative!
        let c250 = matrix
            .iter()
            .find(|c| c.gas_units == 250_000 && c.priority_fee_wei_per_gas == 0)
            .unwrap();
        assert!(!c250.profitable_pre_tax);
        assert_eq!(c250.tax_borrow_unit, 0);

        let be = compute_breakeven_gas_units(
            1_224_054_526_163,
            0,
            455_276_688,
            5_000_000,
            0,
            "WETH",
            None,
        )
        .unwrap();
        assert_eq!(be, 244_719);
    }

    #[test]
    fn test_missing_usdc_ref_rate_fails_closed() {
        let m = build_sensitivity_matrix(
            "USDC",
            25_000_000,
            25_001_359,
            5_000_000,
            0,
            455_276_688,
            None,
            &[(0, "0_gwei")],
        );
        assert!(m.is_none());
    }

    #[test]
    fn test_nearest_rank_percentiles() {
        let mut s = vec![500, 100, 400, 200, 300];
        let p = compute_priority_percentiles(&mut s, "test");
        assert_eq!(p.min_wei, Some(100));
        assert_eq!(p.p50_wei, Some(300));
        assert_eq!(p.max_wei, Some(500));
        assert_eq!(p.sample_count, 5);
    }
}
