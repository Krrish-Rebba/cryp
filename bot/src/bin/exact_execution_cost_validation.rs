use alloy::consensus::{SignableTransaction, TxEip1559, TxEnvelope};
use alloy::eips::eip2718::Encodable2718;
use alloy::eips::BlockId;
use alloy::network::TxSignerSync;
use alloy::primitives::{Address, Bytes, TxKind, B256, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::signers::local::PrivateKeySigner;
use alloy::sol;
use alloy::sol_types::{SolCall, SolValue};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use shared::calldata::{compute_min_onchain_profit_from_pct, encode_execute_arbitrage_multi};
use shared::opportunity_verifier::compute_post_tax_net_wei;
use shared::tx_cost::{IGasPriceOracleCost, BASE_GAS_PRICE_ORACLE_ADDRESS};
use shared::types::{DexKind, SwapLegSpec};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::str::FromStr;

const BASE_CHAIN_ID: u64 = 8453;
const DEFAULT_RPC_URL: &str = "https://base-mainnet.public.blastapi.io";
const BALANCER_V2_VAULT: &str = "0xBA12222222228d8Ba445958a75a0704d566BF2C8";
const WETH_BASE: &str = "0x4200000000000000000000000000000000000006";
const USDC_BASE: &str = "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913";

// Well-known public Anvil/Hardhat throwaway account #0 key — strictly for local ephemeral fork
// simulation and offline EIP-1559 RLP envelope L1-fee sizing. ZERO real funds, ZERO mainnet tx.
const ANVIL_THROW_AWAY_KEY: &str =
    "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
const ANVIL_OWNER_ADDR: &str = "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266";

const PROD_MIN_NET_PROFIT_INR: f64 = 1.0;
const PROD_USD_INR_RATE: f64 = 85.0;

const UNI_V2_ROUTER: &str = "0x4752ba5DBc23f44D87826276BF6Fd6b1C372aD24";
const UNI_V3_SWAP_ROUTER_02: &str = "0x2626664c2603336E57B271c5C0b26F421741e481";
const AERO_V2_ROUTER: &str = "0xcF77a3Ba9A5CA399B7c97c74d54e5b1Beb874E43";

// Known Base Universal Router / aggregator routers for priority-fee classification.
const DEX_AGGREGATOR_ROUTERS: &[(&str, &str)] = &[
    (
        "0x3fc91a3afd70395cd496c647d5a6cc9d4b2b7fad",
        "UniswapUniversalRouterV1",
    ),
    (
        "0x6ff5693b99212da76ad316178a184ab56d299b43",
        "UniswapUniversalRouterV2",
    ),
    ("0x1111111254eeb25477b68fb85ed929f73a960582", "1inchV5"),
    ("0x111111125421ca6dc452d289314280a0f8842a65", "1inchV6"),
    ("0x19ceead7105607cd444f5ad10dd51356436095a1", "OdosV2"),
    ("0xdef171fe48cf0115b1d80b88dc8eab59176fee57", "ParaSwapV5"),
    ("0x6131b5fae19ea4f9d964eac0408e4408b66337b5", "KyberSwap"),
    (
        "0x9dda6ef3d919c9bc8885d5560999a3640431e8e6",
        "MetaMaskSwapRouter",
    ),
    ("0x558b0885b274115c14d3a464c3b6f57d47c18a11", "OKXDexRouter"),
    (
        "0x4752ba5dbc23f44d87826276bf6fd6b1c372ad24",
        "UniswapV2Router",
    ),
    (
        "0x2626664c2603336e57b271c5c0b26f421741e481",
        "UniswapV3SwapRouter02",
    ),
    (
        "0xcf77a3ba9a5ca399b7c97c74d54e5b1beb874e43",
        "AerodromeV2Router",
    ),
    (
        "0xbe6d8f0d05cc4be24d5167a3ef062215be6d18a5",
        "AerodromeCLRouter",
    ),
];

// Canonical Uniswap V2 / V3 Swap event topic0 hashes.
const SWAP_TOPIC_UNI_V2: &str =
    "0xd78ad95fa46c994b6551d0da85fc275fe613ce37657fb8d5e3d130840159d822";
const SWAP_TOPIC_UNI_V3: &str =
    "0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67";

sol! {
    #[sol(rpc)]
    interface IBalancerVaultV2 {
        function getProtocolFeesCollector() external view returns (address);
    }

    #[sol(rpc)]
    interface IProtocolFeesCollectorV2 {
        function getFlashLoanFeePercentage() external view returns (uint256);
    }

    interface IFlashArbExecutorAdmin {
        function setApprovedRouter(address _router, bool _approved) external;
    }
}

struct AnvilGuard(Child);
impl Drop for AnvilGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Debug, Deserialize)]
struct PriorCalibrationReport {
    from_block: u64,
    to_block: u64,
    pool_metadata: Vec<PriorPoolMeta>,
    candidates: Vec<PriorCandidate>,
    loan_size_sweeps: Vec<PriorSweepPoint>,
}

#[derive(Debug, Deserialize, Clone)]
struct PriorPoolMeta {
    pool: String,
    protocol: String,
    router: String,
    factory: String,
    fee_or_tick_spacing: i32,
    stable: bool,
}

#[derive(Debug, Deserialize, Clone)]
struct PriorCandidate {
    index: usize,
    block_number: u64,
    block_hash: String,
    borrow_asset: String,
    leg1_pool: String,
    leg2_pool: String,
    loan_amount_unit: u128,
    obs_rpc_leg1_out: Option<u128>,
    obs_rpc_leg2_out: Option<u128>,
    obs_gross_spread_borrow_unit: Option<i128>,
    next_block_number: u64,
    next_parent_hash_ok: bool,
    next_rpc_leg2_out: Option<u128>,
    spread_survived_next_block: bool,
    actual_calldata_l1_fee_eth_wei: Option<u128>,
    synthetic_452b_l1_fee_eth_wei: Option<u128>,
    base_fee_per_gas_wei: Option<u128>,
    flash_fee_borrow_unit: Option<u128>,
    ref_usdc_per_eth_e6: Option<u128>,
}

#[derive(Debug, Deserialize, Clone)]
struct PriorSweepPoint {
    block_number: u64,
    borrow_asset: String,
    leg1_pool: String,
    leg2_pool: String,
    loan_amount_unit: u128,
    rpc_leg1_out: Option<u128>,
    rpc_leg2_out: Option<u128>,
    gross_spread_borrow_unit: Option<i128>,
    flash_fee_borrow_unit: Option<u128>,
}

#[derive(Debug, Clone, Serialize)]
struct PriorityCategoryStats {
    category: String,
    sample_count: usize,
    insufficient_sample: bool,
    min_wei: Option<u128>,
    p25_wei: Option<u128>,
    p50_wei: Option<u128>,
    p75_wei: Option<u128>,
    p90_wei: Option<u128>,
    max_wei: Option<u128>,
    note: String,
}

#[derive(Debug, Clone, Serialize)]
struct ForkSimResult {
    mode: String,
    min_onchain_profit_param: String,
    eth_estimate_gas: Option<u64>,
    tx_status_success: Option<bool>,
    receipt_gas_used: Option<u64>,
    revert_reason: Option<String>,
    executor_balance_delta_borrow_unit: Option<i128>,
}

#[derive(Debug, Clone, Serialize)]
struct ValidatedCandidateEntry {
    index: usize,
    block_number: u64,
    block_hash: String,
    borrow_asset: String,
    leg1_pool: String,
    leg2_pool: String,
    loan_amount_unit: u128,
    obs_rpc_leg1_out: Option<u128>,
    obs_rpc_leg2_out: Option<u128>,
    obs_gross_spread_borrow_unit: Option<i128>,
    next_block_number: u64,
    next_parent_hash_ok: bool,
    next_rpc_leg2_out: Option<u128>,
    spread_survived_next_block: bool,
    eth_inr_rate_used: Option<f64>,
    prod_min_onchain_profit_borrow_unit: Option<u128>,
    exact_calldata_len_bytes: Option<usize>,
    signed_tx_len_bytes: Option<usize>,
    envelope_overhead_bytes: Option<usize>,
    abi_calldata_l1_fee_eth_wei: Option<u128>,
    signed_tx_l1_fee_eth_wei: Option<u128>,
    l1_fee_envelope_delta_wei: Option<i128>,
    phase_0_8_0_2_4_calldata_l1_fee_eth_wei: Option<u128>,
    phase_0_8_0_2_3_synthetic_l1_fee_eth_wei: Option<u128>,
    fork_sim_exact_prod: ForkSimResult,
    fork_sim_diagnostic_1wei: ForkSimResult,
    measured_fork_gas_used: Option<u64>,
    base_fee_per_gas_wei: Option<u128>,
    flash_fee_borrow_unit: Option<u128>,
    pre_tax_net_at_measured_gas_0_gwei: Option<i128>,
    pre_tax_net_at_measured_gas_ordinary_p50: Option<i128>,
    pre_tax_net_at_measured_gas_dex_p50: Option<i128>,
    pre_tax_net_at_measured_gas_0_001_gwei: Option<i128>,
    pre_tax_net_at_measured_gas_0_01_gwei: Option<i128>,
    post_tax_net_at_measured_gas_0_gwei: Option<i128>,
    verdict_at_measured_gas_0_gwei: String,
    verdict_at_measured_gas_0_001_gwei: String,
}

#[derive(Debug, Clone, Serialize)]
struct RecalculatedSweepPoint {
    block_number: u64,
    borrow_asset: String,
    leg1_pool: String,
    leg2_pool: String,
    loan_amount_unit: u128,
    rpc_leg1_out: Option<u128>,
    rpc_leg2_out: Option<u128>,
    gross_spread_borrow_unit: Option<i128>,
    measured_gas_units_used: Option<u64>,
    exact_calldata_len_bytes: Option<usize>,
    signed_tx_len_bytes: Option<usize>,
    abi_calldata_l1_fee_eth_wei: Option<u128>,
    signed_tx_l1_fee_eth_wei: Option<u128>,
    flash_fee_borrow_unit: Option<u128>,
    pre_tax_net_at_0_gwei: Option<i128>,
    pre_tax_net_at_0_001_gwei: Option<i128>,
    profitable_at_0_gwei: bool,
    profitable_at_0_001_gwei: bool,
}

#[derive(Debug, Clone, Serialize)]
struct Phase080241Report {
    chain_id: u64,
    from_block: u64,
    to_block: u64,
    prior_calibration_report: String,
    rpc_url_redacted: String,
    executor_contract: String,
    prod_min_net_profit_inr: f64,
    prod_usd_inr_rate: f64,
    anvil_version: String,
    overall_conclusion: String,
    conclusion_rationale: String,
    total_candidates: usize,
    fork_diagnostic_1wei_succeeded: usize,
    fork_diagnostic_1wei_reverted: usize,
    fork_exact_prod_succeeded: usize,
    fork_exact_prod_reverted: usize,
    measured_gas_min: Option<u64>,
    measured_gas_p50: Option<u64>,
    measured_gas_max: Option<u64>,
    profitable_at_measured_gas_0_gwei: usize,
    profitable_at_measured_gas_ordinary_p50: usize,
    profitable_at_measured_gas_dex_p50: usize,
    profitable_at_measured_gas_0_001_gwei: usize,
    profitable_at_measured_gas_0_01_gwei: usize,
    incomplete_evidence_count: usize,
    sweep_total: usize,
    sweep_profitable_at_0_gwei: usize,
    sweep_profitable_at_0_001_gwei: usize,
    priority_fee_breakdown: Vec<PriorityCategoryStats>,
    comparison_vs_phase_0_8_0_2_4: BTreeMap<String, String>,
    limitations: Vec<String>,
    candidates: Vec<ValidatedCandidateEntry>,
    loan_size_sweeps: Vec<RecalculatedSweepPoint>,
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

fn compute_cat_stats(category: &str, samples: &mut [u128], note: &str) -> PriorityCategoryStats {
    samples.sort_unstable();
    let n = samples.len();
    PriorityCategoryStats {
        category: category.to_string(),
        sample_count: n,
        insufficient_sample: n < 20,
        min_wei: samples.first().copied(),
        p25_wei: nearest_rank_u128(samples, 25, 100),
        p50_wei: nearest_rank_u128(samples, 50, 100),
        p75_wei: nearest_rank_u128(samples, 75, 100),
        p90_wei: nearest_rank_u128(samples, 90, 100),
        max_wei: samples.last().copied(),
        note: note.to_string(),
    }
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

fn compute_prod_min_profit_borrow_unit(
    borrow_asset: &str,
    loan: u128,
    bal_fee_pct_e18: U256,
    ref_usdc_per_eth_e6: Option<u128>,
) -> Option<(u128, f64)> {
    let usdc_per_eth_e6 = ref_usdc_per_eth_e6?;
    let eth_usd = (usdc_per_eth_e6 as f64) / 1_000_000.0;
    let eth_inr = eth_usd * PROD_USD_INR_RATE;
    let min_weth_wei_u256 = compute_min_onchain_profit_from_pct(
        loan,
        bal_fee_pct_e18,
        PROD_MIN_NET_PROFIT_INR,
        eth_inr,
    )
    .ok()?;
    let min_weth_wei = u128::try_from(min_weth_wei_u256).ok()?;
    let min_borrow = if borrow_asset == "WETH" {
        min_weth_wei
    } else {
        convert_eth_wei_to_borrow_unit(min_weth_wei, "USDC", Some(usdc_per_eth_e6))?
    };
    Some((min_borrow, eth_inr))
}

fn build_signed_eip1559_raw_tx(
    to: Address,
    calldata: Bytes,
    gas_limit: u64,
    max_fee_per_gas: u128,
    max_priority_fee_per_gas: u128,
    nonce: u64,
) -> Result<Bytes> {
    let signer = PrivateKeySigner::from_str(ANVIL_THROW_AWAY_KEY)?;
    let mut tx = TxEip1559 {
        chain_id: BASE_CHAIN_ID,
        nonce,
        gas_limit,
        max_fee_per_gas,
        max_priority_fee_per_gas,
        to: TxKind::Call(to),
        value: U256::ZERO,
        access_list: Default::default(),
        input: calldata,
    };
    let sig = signer.sign_transaction_sync(&mut tx)?;
    let signed = tx.into_signed(sig);
    let mut out = Vec::new();
    TxEnvelope::Eip1559(signed).encode_2718(&mut out);
    Ok(Bytes::from(out))
}

fn compute_net_and_verdict(
    borrow_asset: &str,
    gross: Option<i128>,
    flash_fee: Option<u128>,
    l1_eth: Option<u128>,
    base_fee: Option<u128>,
    gas_units: Option<u64>,
    prio_wei: u128,
    ref_usdc_per_eth_e6: Option<u128>,
) -> (Option<i128>, Option<i128>, String) {
    let (Some(g), Some(ff), Some(l1), Some(bf), Some(gu)) =
        (gross, flash_fee, l1_eth, base_fee, gas_units)
    else {
        return (None, None, "UNKNOWN_INCOMPLETE_EVIDENCE".to_string());
    };
    let Some(l1_b) = convert_eth_wei_to_borrow_unit(l1, borrow_asset, ref_usdc_per_eth_e6) else {
        return (None, None, "UNKNOWN_INCOMPLETE_EVIDENCE".to_string());
    };
    let l2_eth = bf.saturating_add(prio_wei).saturating_mul(gu as u128);
    let Some(l2_b) = convert_eth_wei_to_borrow_unit(l2_eth, borrow_asset, ref_usdc_per_eth_e6)
    else {
        return (None, None, "UNKNOWN_INCOMPLETE_EVIDENCE".to_string());
    };
    let pre = g
        .saturating_sub(ff as i128)
        .saturating_sub(l2_b as i128)
        .saturating_sub(l1_b as i128);
    let post = if pre > 0 {
        compute_post_tax_net_wei(pre as u128)
            .ok()
            .map(|(_, net)| net as i128)
    } else {
        Some(pre)
    };
    let verdict = if pre > 0 {
        "POSITIVE_NET_AT_MEASURED_GAS".to_string()
    } else {
        "NEGATIVE_NET_AT_MEASURED_GAS".to_string()
    };
    (Some(pre), post, verdict)
}

fn find_free_port() -> Result<u16> {
    let l = TcpListener::bind("127.0.0.1:0")?;
    Ok(l.local_addr()?.port())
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

async fn wait_for_anvil(anvil_url: &str) -> Result<()> {
    let p = ProviderBuilder::new().on_http(anvil_url.parse()?);
    for _ in 0..80 {
        if p.get_block_number().await.is_ok() {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    anyhow::bail!("Timed out waiting for Anvil at {anvil_url}")
}

fn parse_args() -> Result<(String, PathBuf, PathBuf, PathBuf, PathBuf)> {
    let mut rpc_url = std::env::var("RPC_URL").unwrap_or_else(|_| DEFAULT_RPC_URL.to_string());
    let mut input = PathBuf::from("reports/phase_0_8_0_2_4_candidate_economics_calibration.json");
    let mut output =
        PathBuf::from("reports/phase_0_8_0_2_4_1_exact_execution_cost_validation.json");
    let home = std::env::var("USERPROFILE").unwrap_or_else(|_| ".".to_string());
    let mut anvil_bin = PathBuf::from(&home)
        .join(".foundry")
        .join("bin")
        .join("anvil.exe");
    let mut artifact = PathBuf::from(&home)
        .join(".cryp_contracts_build")
        .join("out")
        .join("FlashArbExecutor.sol")
        .join("FlashArbExecutor.json");

    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--rpc-url" => {
                i += 1;
                rpc_url = args.get(i).context("--rpc-url")?.clone();
            }
            "--input" => {
                i += 1;
                input = PathBuf::from(args.get(i).context("--input")?);
            }
            "--output" => {
                i += 1;
                output = PathBuf::from(args.get(i).context("--output")?);
            }
            "--anvil" => {
                i += 1;
                anvil_bin = PathBuf::from(args.get(i).context("--anvil")?);
            }
            "--artifact" => {
                i += 1;
                artifact = PathBuf::from(args.get(i).context("--artifact")?);
            }
            other => anyhow::bail!("Unknown arg: {other}"),
        }
        i += 1;
    }
    Ok((rpc_url, input, output, anvil_bin, artifact))
}

async fn run_fork_call<P, T>(
    anvil_provider: &P,
    from: Address,
    to: Address,
    calldata: Bytes,
    gas_limit: u64,
    mode: &str,
    min_profit_str: &str,
    borrow_token: Address,
) -> ForkSimResult
where
    P: Provider<T>,
    T: alloy::transports::Transport + Clone,
{
    let tx_obj = serde_json::json!({
        "from": format!("{from:?}"),
        "to": format!("{to:?}"),
        "data": format!("0x{}", alloy::hex::encode(&calldata)),
        "gas": format!("0x{gas_limit:x}"),
    });
    let est_gas: Option<u64> = anvil_provider
        .raw_request::<_, String>("eth_estimateGas".into(), (tx_obj.clone(),))
        .await
        .ok()
        .and_then(|s| {
            s.strip_prefix("0x")
                .and_then(|h| u64::from_str_radix(h, 16).ok())
        });

    // Read executor ERC20 balance before call
    let bal_calldata = {
        let mut d = Vec::with_capacity(36);
        d.extend_from_slice(&alloy::hex::decode("70a08231").unwrap()); // balanceOf(address)
        d.extend_from_slice(&to.abi_encode());
        format!("0x{}", alloy::hex::encode(d))
    };
    let bal_before: Option<u128> = anvil_provider
        .raw_request::<_, String>(
            "eth_call".into(),
            (
                serde_json::json!({ "to": format!("{borrow_token:?}"), "data": bal_calldata }),
                "latest",
            ),
        )
        .await
        .ok()
        .and_then(|s| {
            s.strip_prefix("0x")
                .and_then(|h| u128::from_str_radix(h, 16).ok())
        });

    let send_res = anvil_provider
        .raw_request::<_, String>("eth_sendTransaction".into(), (tx_obj,))
        .await;
    let tx_hash = match send_res {
        Ok(h) => h,
        Err(e) => {
            return ForkSimResult {
                mode: mode.to_string(),
                min_onchain_profit_param: min_profit_str.to_string(),
                eth_estimate_gas: est_gas,
                tx_status_success: Some(false),
                receipt_gas_used: None,
                revert_reason: Some(e.to_string()),
                executor_balance_delta_borrow_unit: None,
            };
        }
    };

    // Wait briefly for Anvil automine receipt
    let mut rcpt_opt = None;
    for _ in 0..40 {
        if let Ok(r) = anvil_provider
            .raw_request::<_, serde_json::Value>(
                "eth_getTransactionReceipt".into(),
                (tx_hash.clone(),),
            )
            .await
        {
            if !r.is_null() {
                rcpt_opt = Some(r);
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    let Some(rcpt) = rcpt_opt else {
        return ForkSimResult {
            mode: mode.to_string(),
            min_onchain_profit_param: min_profit_str.to_string(),
            eth_estimate_gas: est_gas,
            tx_status_success: None,
            receipt_gas_used: None,
            revert_reason: Some("Receipt timeout on Anvil".to_string()),
            executor_balance_delta_borrow_unit: None,
        };
    };

    let status_ok = rcpt
        .get("status")
        .and_then(|v| v.as_str())
        .map(|s| s == "0x1");
    let gas_used = parse_hex_u64(rcpt.get("gasUsed"));

    let bal_after: Option<u128> = anvil_provider
        .raw_request::<_, String>(
            "eth_call".into(),
            (
                serde_json::json!({ "to": format!("{borrow_token:?}"), "data": bal_calldata }),
                "latest",
            ),
        )
        .await
        .ok()
        .and_then(|s| {
            s.strip_prefix("0x")
                .and_then(|h| u128::from_str_radix(h, 16).ok())
        });

    let delta = match (bal_before, bal_after) {
        (Some(b), Some(a)) => Some((a as i128) - (b as i128)),
        _ => None,
    };

    let revert_reason = if status_ok == Some(false) {
        Some("Transaction reverted on-chain (status=0x0)".to_string())
    } else {
        None
    };

    ForkSimResult {
        mode: mode.to_string(),
        min_onchain_profit_param: min_profit_str.to_string(),
        eth_estimate_gas: est_gas,
        tx_status_success: status_ok,
        receipt_gas_used: gas_used,
        revert_reason,
        executor_balance_delta_borrow_unit: delta,
    }
}

async fn deploy_flash_arb_executor<P, T>(
    anvil_provider: &P,
    from: Address,
    creation_bytecode: &Bytes,
    balancer_vault: Address,
    routers_to_approve: &[Address],
) -> Result<Address>
where
    P: Provider<T>,
    T: alloy::transports::Transport + Clone,
{
    let args_encoded = (balancer_vault, from, U256::ZERO).abi_encode_params();
    let mut deploy_data = Vec::with_capacity(creation_bytecode.len() + args_encoded.len());
    deploy_data.extend_from_slice(creation_bytecode);
    deploy_data.extend_from_slice(&args_encoded);

    let tx_hash: String = anvil_provider
        .raw_request(
            "eth_sendTransaction".into(),
            (serde_json::json!({
                "from": format!("{from:?}"),
                "data": format!("0x{}", alloy::hex::encode(&deploy_data)),
                "gas": "0x5b8d80", // 6,000,000
            }),),
        )
        .await?;

    let mut exec_addr_opt = None;
    for _ in 0..40 {
        if let Ok(r) = anvil_provider
            .raw_request::<_, serde_json::Value>(
                "eth_getTransactionReceipt".into(),
                (tx_hash.clone(),),
            )
            .await
        {
            if !r.is_null() {
                let status = r.get("status").and_then(|v| v.as_str()).unwrap_or("0x0");
                anyhow::ensure!(status == "0x1", "FlashArbExecutor deploy reverted: {r}");
                let addr_str = r
                    .get("contractAddress")
                    .and_then(|v| v.as_str())
                    .context("Missing contractAddress on deploy receipt")?;
                exec_addr_opt = Some(Address::from_str(addr_str)?);
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let exec_addr = exec_addr_opt.context("Deploy receipt timed out")?;

    // Approve production routers on the freshly deployed executor so _launchFlashLoan runs.
    for &router in routers_to_approve {
        let call = IFlashArbExecutorAdmin::setApprovedRouterCall {
            _router: router,
            _approved: true,
        };
        let approve_tx: String = anvil_provider
            .raw_request(
                "eth_sendTransaction".into(),
                (serde_json::json!({
                    "from": format!("{from:?}"),
                    "to": format!("{exec_addr:?}"),
                    "data": format!("0x{}", alloy::hex::encode(call.abi_encode())),
                    "gas": "0x186a0", // 100,000
                }),),
            )
            .await?;
        for _ in 0..40 {
            if let Ok(r) = anvil_provider
                .raw_request::<_, serde_json::Value>(
                    "eth_getTransactionReceipt".into(),
                    (approve_tx.clone(),),
                )
                .await
            {
                if !r.is_null() {
                    let status = r.get("status").and_then(|v| v.as_str()).unwrap_or("0x0");
                    anyhow::ensure!(status == "0x1", "setApprovedRouter reverted for {router:?}");
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }
    Ok(exec_addr)
}

#[tokio::main]
async fn main() -> Result<()> {
    let (rpc_url, input_path, output_path, anvil_bin, artifact_path) = parse_args()?;
    let raw_in = std::fs::read_to_string(&input_path)?;
    let prior: PriorCalibrationReport = serde_json::from_str(&raw_in)?;

    let art_raw = std::fs::read_to_string(&artifact_path).with_context(|| {
        format!(
            "Failed to read compiled artifact {}",
            artifact_path.display()
        )
    })?;
    let art_json: serde_json::Value = serde_json::from_str(&art_raw)?;
    let bc_hex = art_json["bytecode"]["object"]
        .as_str()
        .context("Missing bytecode.object")?
        .strip_prefix("0x")
        .context("Bytecode missing 0x prefix")?;
    let creation_bytecode = Bytes::from(alloy::hex::decode(bc_hex)?);

    let anvil_ver = Command::new(&anvil_bin)
        .arg("--version")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|_| "unknown".to_string());

    let provider = ProviderBuilder::new().on_http(rpc_url.parse()?);
    let max_retries = 8usize;
    let weth = Address::from_str(WETH_BASE)?;
    let usdc = Address::from_str(USDC_BASE)?;
    let vault_addr = Address::from_str(BALANCER_V2_VAULT)?;
    let owner = Address::from_str(ANVIL_OWNER_ADDR)?;
    let oracle_addr = Address::from_str(BASE_GAS_PRICE_ORACLE_ADDRESS)?;
    let oracle = IGasPriceOracleCost::new(oracle_addr, &provider);
    let vault = IBalancerVaultV2::new(vault_addr, &provider);

    let router_map: HashMap<String, &'static str> = DEX_AGGREGATOR_ROUTERS
        .iter()
        .map(|&(k, v)| (k.to_string(), v))
        .collect();

    let mut pool_specs: HashMap<String, SwapLegSpec> = HashMap::new();
    for pm in &prior.pool_metadata {
        let kind = match pm.protocol.as_str() {
            "UniswapV3" => DexKind::UniswapV3,
            "AerodromeV2" => DexKind::AerodromeV2,
            "UniswapV2" => DexKind::UniswapV2,
            "AerodromeCL" => DexKind::AerodromeCL,
            other => anyhow::bail!("Unsupported protocol {other}"),
        };
        pool_specs.insert(
            pm.pool.to_lowercase(),
            SwapLegSpec {
                kind,
                router: Address::from_str(&pm.router)?,
                factory: Address::from_str(&pm.factory)?,
                fee_or_tick_spacing: pm.fee_or_tick_spacing,
                stable: pm.stable,
            },
        );
    }

    // 1. Priority-fee research across all 12 candidate blocks: ordinary vs DEX/Universal Router vs multi-swap.
    let unique_blocks: BTreeSet<u64> = prior.candidates.iter().map(|c| c.block_number).collect();
    let mut ordinary_prio: Vec<u128> = Vec::new();
    let mut dex_router_prio: Vec<u128> = Vec::new();
    let mut multiswap_prio: Vec<u128> = Vec::new();
    let mut block_bal_pct: HashMap<u64, Option<U256>> = HashMap::new();
    let mut block_ref_rate: HashMap<u64, Option<u128>> = HashMap::new();
    for c in &prior.candidates {
        if c.ref_usdc_per_eth_e6.is_some() {
            block_ref_rate.insert(c.block_number, c.ref_usdc_per_eth_e6);
        }
    }

    // Fallback reference ETH/USD rate if a block only had WETH candidates: query the closest known rate.
    let fallback_ref_rate: Option<u128> =
        prior.candidates.iter().find_map(|c| c.ref_usdc_per_eth_e6);

    for &bnum in &unique_blocks {
        let blk_tag = format!("0x{bnum:x}");
        let blk_json: serde_json::Value = retry_rpc(max_retries, "prio_get_block", || async {
            let v: serde_json::Value = provider
                .raw_request("eth_getBlockByNumber".into(), (blk_tag.clone(), true))
                .await?;
            Ok(v)
        })
        .await?;
        let base_fee_opt = parse_hex_u128(blk_json.get("baseFeePerGas"));
        let blk_hash_str = blk_json.get("hash").and_then(|v| v.as_str()).unwrap_or("");
        if let Ok(bh) = B256::from_str(blk_hash_str) {
            let bid = BlockId::Hash(bh.into());
            let bal_pct = match retry_rpc(max_retries, "bal_col", || async {
                Ok(vault.getProtocolFeesCollector().block(bid).call().await?._0)
            })
            .await
            {
                Ok(ca) => {
                    let col = IProtocolFeesCollectorV2::new(ca, &provider);
                    retry_rpc(max_retries, "bal_pct", || async {
                        Ok(col.getFlashLoanFeePercentage().block(bid).call().await?._0)
                    })
                    .await
                    .ok()
                }
                Err(_) => None,
            };
            block_bal_pct.insert(bnum, bal_pct);
        }

        // Try eth_getBlockReceipts to accurately identify multi-swap transactions (>= 2 Swap logs).
        let receipts_by_tx: HashMap<String, serde_json::Value> = provider
            .raw_request::<_, Vec<serde_json::Value>>(
                "eth_getBlockReceipts".into(),
                (blk_tag.clone(),),
            )
            .await
            .map(|arr| {
                arr.into_iter()
                    .filter_map(|r| {
                        let h = r.get("transactionHash")?.as_str()?.to_lowercase();
                        Some((h, r))
                    })
                    .collect()
            })
            .unwrap_or_default();

        if let Some(txs) = blk_json.get("transactions").and_then(|v| v.as_array()) {
            for tx in txs {
                let tx_type = tx.get("type").and_then(|v| v.as_str()).unwrap_or("0x0");
                if tx_type == "0x7e" {
                    continue;
                }
                let Some(bf) = base_fee_opt else {
                    continue;
                };
                let txh_lower = tx
                    .get("hash")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_lowercase())
                    .unwrap_or_default();
                let to_lower = tx
                    .get("to")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_lowercase())
                    .unwrap_or_default();
                let rcpt = receipts_by_tx.get(&txh_lower);
                let prio_opt = if let Some(eff) =
                    rcpt.and_then(|r| parse_hex_u128(r.get("effectiveGasPrice")))
                {
                    eff.checked_sub(bf)
                } else if let Some(gp) = parse_hex_u128(tx.get("gasPrice")) {
                    gp.checked_sub(bf)
                } else if let (Some(mf), Some(mp)) = (
                    parse_hex_u128(tx.get("maxFeePerGas")),
                    parse_hex_u128(tx.get("maxPriorityFeePerGas")),
                ) {
                    mf.checked_sub(bf).map(|cap| cap.min(mp))
                } else {
                    None
                };
                let Some(prio) = prio_opt else {
                    continue;
                };

                let swap_count = rcpt
                    .and_then(|r| r.get("logs").and_then(|l| l.as_array()))
                    .map(|logs| {
                        logs.iter()
                            .filter(|lg| {
                                let t0 = lg
                                    .get("topics")
                                    .and_then(|ts| ts.as_array())
                                    .and_then(|ts| ts.first())
                                    .and_then(|x| x.as_str())
                                    .map(|s| s.to_lowercase());
                                matches!(
                                    t0.as_deref(),
                                    Some(SWAP_TOPIC_UNI_V2) | Some(SWAP_TOPIC_UNI_V3)
                                )
                            })
                            .count()
                    })
                    .unwrap_or(0);

                let is_known_router = router_map.contains_key(&to_lower);
                if swap_count >= 2 {
                    multiswap_prio.push(prio);
                }
                if is_known_router || swap_count >= 1 {
                    dex_router_prio.push(prio);
                } else {
                    ordinary_prio.push(prio);
                }
            }
        }
    }

    let ordinary_stats = compute_cat_stats(
        "ORDINARY_NON_DEX_INCLUDED_TX",
        &mut ordinary_prio,
        "Non-deposit transactions without Swap logs or known DEX/aggregator router destination.",
    );
    let dex_stats = compute_cat_stats(
        "DEX_UNIVERSAL_ROUTER_OR_SWAP_TX",
        &mut dex_router_prio,
        "Non-deposit transactions calling known DEX/Universal Router/aggregator or emitting >=1 Swap log.",
    );
    let multiswap_stats = compute_cat_stats(
        "MULTISWAP_ARB_LIKE_TX",
        &mut multiswap_prio,
        "Non-deposit transactions emitting >=2 Uniswap V2/V3 Swap logs (arb/aggregator proxy; not proof of winning arb).",
    );

    let ord_p50 = ordinary_stats.p50_wei.unwrap_or(0);
    let dex_p50 = dex_stats.p50_wei.unwrap_or(ord_p50);

    // 2. Group candidates by block and run real Anvil historical fork simulations for ALL 21 candidates.
    let mut cands_by_block: BTreeMap<u64, Vec<&PriorCandidate>> = BTreeMap::new();
    for c in &prior.candidates {
        cands_by_block.entry(c.block_number).or_default().push(c);
    }

    let mut validated_entries: Vec<ValidatedCandidateEntry> = Vec::new();
    let mut gas_by_route: HashMap<(String, String, String), u64> = HashMap::new();
    let mut fork_diag_ok = 0usize;
    let mut fork_diag_rev = 0usize;
    let mut fork_prod_ok = 0usize;
    let mut fork_prod_rev = 0usize;
    let mut measured_gas_list: Vec<u64> = Vec::new();
    let mut prof_0 = 0usize;
    let mut prof_ord_p50 = 0usize;
    let mut prof_dex_p50 = 0usize;
    let mut prof_001 = 0usize;
    let mut prof_01 = 0usize;
    let mut incomplete_cnt = 0usize;

    for (&bnum, block_cands) in &cands_by_block {
        let port = find_free_port()?;
        let anvil_url = format!("http://127.0.0.1:{port}");
        eprintln!(
            "INFO starting Anvil fork block={bnum} port={port} candidates={}",
            block_cands.len()
        );
        let child = Command::new(&anvil_bin)
            .args([
                "--fork-url",
                &rpc_url,
                "--fork-block-number",
                &bnum.to_string(),
                "--host",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--chain-id",
                &BASE_CHAIN_ID.to_string(),
                "--silent",
                "--no-rate-limit",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("Failed to spawn anvil at {}", anvil_bin.display()))?;
        let _guard = AnvilGuard(child);
        wait_for_anvil(&anvil_url).await?;
        let anvil_provider = ProviderBuilder::new().on_http(anvil_url.parse()?);

        // Deploy exact compiled FlashArbExecutor bytecode and approve routers on this historical fork.
        let routers = [
            Address::from_str(UNI_V2_ROUTER)?,
            Address::from_str(UNI_V3_SWAP_ROUTER_02)?,
            Address::from_str(AERO_V2_ROUTER)?,
        ];
        let exec_addr = deploy_flash_arb_executor(
            &anvil_provider,
            owner,
            &creation_bytecode,
            vault_addr,
            &routers,
        )
        .await?;
        let bal_pct = block_bal_pct
            .get(&bnum)
            .copied()
            .flatten()
            .unwrap_or(U256::ZERO);
        let ref_rate_block = block_ref_rate
            .get(&bnum)
            .copied()
            .flatten()
            .or(fallback_ref_rate);

        // Snapshot clean post-deploy fork state so every candidate runs in full isolation.
        let base_snap_id: String = anvil_provider
            .raw_request("evm_snapshot".into(), ())
            .await?;

        for c in block_cands {
            // Re-snapshot right before each candidate pair (evm_revert consumes the snapshot ID).
            let cand_snap: String = anvil_provider
                .raw_request("evm_snapshot".into(), ())
                .await
                .unwrap_or_else(|_| base_snap_id.clone());
            let l1_spec = pool_specs[&c.leg1_pool.to_lowercase()];
            let l2_spec = pool_specs[&c.leg2_pool.to_lowercase()];
            let (borrow_tok, inter_tok) = if c.borrow_asset == "WETH" {
                (weth, usdc)
            } else {
                (usdc, weth)
            };
            let bhash = B256::from_str(&c.block_hash)?;
            let bid = BlockId::Hash(bhash.into());
            let ref_rate_used = c.ref_usdc_per_eth_e6.or(ref_rate_block);

            let (prod_min_opt, eth_inr_opt) = compute_prod_min_profit_borrow_unit(
                &c.borrow_asset,
                c.loan_amount_unit,
                bal_pct,
                ref_rate_used,
            )
            .map(|(m, r)| (Some(m), Some(r)))
            .unwrap_or((None, None));
            let prod_min_val = prod_min_opt.unwrap_or(1);

            let exact_cd = encode_execute_arbitrage_multi(
                borrow_tok,
                c.loan_amount_unit,
                l1_spec,
                l2_spec,
                inter_tok,
                U256::from(prod_min_val),
            )?;
            let diag_cd = encode_execute_arbitrage_multi(
                borrow_tok,
                c.loan_amount_unit,
                l1_spec,
                l2_spec,
                inter_tok,
                U256::from(1u8),
            )?;

            // Offline signed EIP-1559 envelope sizing using throwaway Anvil key.
            let bf = c.base_fee_per_gas_wei.unwrap_or(5_000_000);
            let signed_raw = build_signed_eip1559_raw_tx(
                exec_addr,
                exact_cd.clone(),
                450_000,
                bf.saturating_add(10_000_000),
                1_000_000,
                1,
            )?;

            let abi_l1 = retry_rpc(max_retries, "oracle_exact_cd_l1", || async {
                Ok(oracle
                    .getL1Fee(exact_cd.clone())
                    .block(bid)
                    .call()
                    .await?
                    ._0)
            })
            .await
            .ok()
            .and_then(|v| u128::try_from(v).ok());
            let signed_l1 = retry_rpc(max_retries, "oracle_signed_tx_l1", || async {
                Ok(oracle
                    .getL1Fee(signed_raw.clone())
                    .block(bid)
                    .call()
                    .await?
                    ._0)
            })
            .await
            .ok()
            .and_then(|v| u128::try_from(v).ok());
            let env_delta = match (signed_l1, abi_l1) {
                (Some(s), Some(a)) => Some((s as i128) - (a as i128)),
                _ => None,
            };

            // Real fork simulations on deployed FlashArbExecutor:
            // Run A: exact production _minOnChainProfit
            let sim_prod = run_fork_call(
                &anvil_provider,
                owner,
                exec_addr,
                exact_cd.clone(),
                1_500_000,
                "EXACT_PROD_MIN_PROFIT",
                &prod_min_val.to_string(),
                borrow_tok,
            )
            .await;
            match sim_prod.tx_status_success {
                Some(true) => fork_prod_ok += 1,
                Some(false) => fork_prod_rev += 1,
                None => {}
            }

            // Run B: diagnostic _minOnChainProfit = 1 wei (full 2-hop flash-loan + swap path gas)
            let _ = anvil_provider
                .raw_request::<_, bool>("evm_revert".into(), (cand_snap.clone(),))
                .await;
            let cand_snap_b: String = anvil_provider
                .raw_request("evm_snapshot".into(), ())
                .await
                .unwrap_or_else(|_| base_snap_id.clone());
            let sim_diag = run_fork_call(
                &anvil_provider,
                owner,
                exec_addr,
                diag_cd,
                1_500_000,
                "DIAGNOSTIC_1_WEI_MIN_PROFIT",
                "1",
                borrow_tok,
            )
            .await;
            let _ = anvil_provider
                .raw_request::<_, bool>("evm_revert".into(), (cand_snap_b,))
                .await;
            match sim_diag.tx_status_success {
                Some(true) => fork_diag_ok += 1,
                Some(false) => fork_diag_rev += 1,
                None => {}
            }

            // Only accept diagnostic fork gas when the full 2-hop flash-loan transaction SUCCEEDED.
            // Never mistake an early revert for full-path execution gas.
            let measured_gas = if sim_diag.tx_status_success == Some(true) {
                sim_diag.receipt_gas_used
            } else {
                None
            };
            if let Some(g) = measured_gas {
                measured_gas_list.push(g);
                gas_by_route
                    .entry((
                        c.borrow_asset.clone(),
                        c.leg1_pool.to_lowercase(),
                        c.leg2_pool.to_lowercase(),
                    ))
                    .or_insert(g);
            }

            let (n0, p0, v0) = compute_net_and_verdict(
                &c.borrow_asset,
                c.obs_gross_spread_borrow_unit,
                c.flash_fee_borrow_unit,
                signed_l1,
                c.base_fee_per_gas_wei,
                measured_gas,
                0,
                c.ref_usdc_per_eth_e6,
            );
            let (nord, _, _) = compute_net_and_verdict(
                &c.borrow_asset,
                c.obs_gross_spread_borrow_unit,
                c.flash_fee_borrow_unit,
                signed_l1,
                c.base_fee_per_gas_wei,
                measured_gas,
                ord_p50,
                c.ref_usdc_per_eth_e6,
            );
            let (ndex, _, _) = compute_net_and_verdict(
                &c.borrow_asset,
                c.obs_gross_spread_borrow_unit,
                c.flash_fee_borrow_unit,
                signed_l1,
                c.base_fee_per_gas_wei,
                measured_gas,
                dex_p50,
                c.ref_usdc_per_eth_e6,
            );
            let (n001, _, v001) = compute_net_and_verdict(
                &c.borrow_asset,
                c.obs_gross_spread_borrow_unit,
                c.flash_fee_borrow_unit,
                signed_l1,
                c.base_fee_per_gas_wei,
                measured_gas,
                1_000_000,
                c.ref_usdc_per_eth_e6,
            );
            let (n01, _, _) = compute_net_and_verdict(
                &c.borrow_asset,
                c.obs_gross_spread_borrow_unit,
                c.flash_fee_borrow_unit,
                signed_l1,
                c.base_fee_per_gas_wei,
                measured_gas,
                10_000_000,
                c.ref_usdc_per_eth_e6,
            );

            if n0.is_none() {
                incomplete_cnt += 1;
            }
            if n0.map(|v| v > 0).unwrap_or(false) {
                prof_0 += 1;
            }
            if nord.map(|v| v > 0).unwrap_or(false) {
                prof_ord_p50 += 1;
            }
            if ndex.map(|v| v > 0).unwrap_or(false) {
                prof_dex_p50 += 1;
            }
            if n001.map(|v| v > 0).unwrap_or(false) {
                prof_001 += 1;
            }
            if n01.map(|v| v > 0).unwrap_or(false) {
                prof_01 += 1;
            }

            validated_entries.push(ValidatedCandidateEntry {
                index: c.index,
                block_number: c.block_number,
                block_hash: c.block_hash.clone(),
                borrow_asset: c.borrow_asset.clone(),
                leg1_pool: c.leg1_pool.clone(),
                leg2_pool: c.leg2_pool.clone(),
                loan_amount_unit: c.loan_amount_unit,
                obs_rpc_leg1_out: c.obs_rpc_leg1_out,
                obs_rpc_leg2_out: c.obs_rpc_leg2_out,
                obs_gross_spread_borrow_unit: c.obs_gross_spread_borrow_unit,
                next_block_number: c.next_block_number,
                next_parent_hash_ok: c.next_parent_hash_ok,
                next_rpc_leg2_out: c.next_rpc_leg2_out,
                spread_survived_next_block: c.spread_survived_next_block,
                eth_inr_rate_used: eth_inr_opt,
                prod_min_onchain_profit_borrow_unit: prod_min_opt,
                exact_calldata_len_bytes: Some(exact_cd.len()),
                signed_tx_len_bytes: Some(signed_raw.len()),
                envelope_overhead_bytes: Some(signed_raw.len().saturating_sub(exact_cd.len())),
                abi_calldata_l1_fee_eth_wei: abi_l1,
                signed_tx_l1_fee_eth_wei: signed_l1,
                l1_fee_envelope_delta_wei: env_delta,
                phase_0_8_0_2_4_calldata_l1_fee_eth_wei: c.actual_calldata_l1_fee_eth_wei,
                phase_0_8_0_2_3_synthetic_l1_fee_eth_wei: c.synthetic_452b_l1_fee_eth_wei,
                fork_sim_exact_prod: sim_prod,
                fork_sim_diagnostic_1wei: sim_diag,
                measured_fork_gas_used: measured_gas,
                base_fee_per_gas_wei: c.base_fee_per_gas_wei,
                flash_fee_borrow_unit: c.flash_fee_borrow_unit,
                pre_tax_net_at_measured_gas_0_gwei: n0,
                pre_tax_net_at_measured_gas_ordinary_p50: nord,
                pre_tax_net_at_measured_gas_dex_p50: ndex,
                pre_tax_net_at_measured_gas_0_001_gwei: n001,
                pre_tax_net_at_measured_gas_0_01_gwei: n01,
                post_tax_net_at_measured_gas_0_gwei: p0,
                verdict_at_measured_gas_0_gwei: v0,
                verdict_at_measured_gas_0_001_gwei: v001,
            });
        }
        // _guard drops here and cleanly terminates Anvil for this block.
    }

    validated_entries.sort_by_key(|e| e.index);

    // 3. Recalculate existing 32 loan-size sweep points using exact production calldata,
    //    signed-tx L1 fee, and measured route fork gas.
    let mut recalc_sweeps = Vec::with_capacity(prior.loan_size_sweeps.len());
    let mut sweep_p0 = 0usize;
    let mut sweep_p001 = 0usize;
    for sp in &prior.loan_size_sweeps {
        let rkey = (
            sp.borrow_asset.clone(),
            sp.leg1_pool.to_lowercase(),
            sp.leg2_pool.to_lowercase(),
        );
        let measured_g = gas_by_route.get(&rkey).copied();
        let l1_spec = pool_specs[&sp.leg1_pool.to_lowercase()];
        let l2_spec = pool_specs[&sp.leg2_pool.to_lowercase()];
        let (borrow_tok, inter_tok) = if sp.borrow_asset == "WETH" {
            (weth, usdc)
        } else {
            (usdc, weth)
        };
        let bal_pct = block_bal_pct
            .get(&sp.block_number)
            .copied()
            .flatten()
            .unwrap_or(U256::ZERO);
        let ref_rate = block_ref_rate
            .get(&sp.block_number)
            .copied()
            .flatten()
            .or(fallback_ref_rate);
        let prod_min = compute_prod_min_profit_borrow_unit(
            &sp.borrow_asset,
            sp.loan_amount_unit,
            bal_pct,
            ref_rate,
        )
        .map(|(m, _)| m)
        .unwrap_or(1);
        let exact_cd = encode_execute_arbitrage_multi(
            borrow_tok,
            sp.loan_amount_unit,
            l1_spec,
            l2_spec,
            inter_tok,
            U256::from(prod_min),
        )?;
        let bf = prior
            .candidates
            .iter()
            .find(|c| c.block_number == sp.block_number)
            .and_then(|c| c.base_fee_per_gas_wei);
        let signed_raw = build_signed_eip1559_raw_tx(
            owner,
            exact_cd.clone(),
            measured_g.unwrap_or(450_000),
            bf.unwrap_or(5_000_000).saturating_add(10_000_000),
            1_000_000,
            1,
        )?;
        let bhash_opt = prior
            .candidates
            .iter()
            .find(|c| c.block_number == sp.block_number)
            .and_then(|c| B256::from_str(&c.block_hash).ok());
        let (abi_l1, signed_l1) = if let Some(bh) = bhash_opt {
            let bid = BlockId::Hash(bh.into());
            let a = retry_rpc(max_retries, "sweep_abi_l1", || async {
                Ok(oracle
                    .getL1Fee(exact_cd.clone())
                    .block(bid)
                    .call()
                    .await?
                    ._0)
            })
            .await
            .ok()
            .and_then(|v| u128::try_from(v).ok());
            let s = retry_rpc(max_retries, "sweep_signed_l1", || async {
                Ok(oracle
                    .getL1Fee(signed_raw.clone())
                    .block(bid)
                    .call()
                    .await?
                    ._0)
            })
            .await
            .ok()
            .and_then(|v| u128::try_from(v).ok());
            (a, s)
        } else {
            (None, None)
        };
        let (n0, _, _) = compute_net_and_verdict(
            &sp.borrow_asset,
            sp.gross_spread_borrow_unit,
            sp.flash_fee_borrow_unit,
            signed_l1,
            bf,
            measured_g,
            0,
            ref_rate,
        );
        let (n001, _, _) = compute_net_and_verdict(
            &sp.borrow_asset,
            sp.gross_spread_borrow_unit,
            sp.flash_fee_borrow_unit,
            signed_l1,
            bf,
            measured_g,
            1_000_000,
            ref_rate,
        );
        let p0 = n0.map(|v| v > 0).unwrap_or(false);
        let p001 = n001.map(|v| v > 0).unwrap_or(false);
        if p0 {
            sweep_p0 += 1;
        }
        if p001 {
            sweep_p001 += 1;
        }
        recalc_sweeps.push(RecalculatedSweepPoint {
            block_number: sp.block_number,
            borrow_asset: sp.borrow_asset.clone(),
            leg1_pool: sp.leg1_pool.clone(),
            leg2_pool: sp.leg2_pool.clone(),
            loan_amount_unit: sp.loan_amount_unit,
            rpc_leg1_out: sp.rpc_leg1_out,
            rpc_leg2_out: sp.rpc_leg2_out,
            gross_spread_borrow_unit: sp.gross_spread_borrow_unit,
            measured_gas_units_used: measured_g,
            exact_calldata_len_bytes: Some(exact_cd.len()),
            signed_tx_len_bytes: Some(signed_raw.len()),
            abi_calldata_l1_fee_eth_wei: abi_l1,
            signed_tx_l1_fee_eth_wei: signed_l1,
            flash_fee_borrow_unit: sp.flash_fee_borrow_unit,
            pre_tax_net_at_0_gwei: n0,
            pre_tax_net_at_0_001_gwei: n001,
            profitable_at_0_gwei: p0,
            profitable_at_0_001_gwei: p001,
        });
    }

    measured_gas_list.sort_unstable();
    let g_min = measured_gas_list.first().copied();
    let g_p50 = if measured_gas_list.is_empty() {
        None
    } else {
        Some(measured_gas_list[measured_gas_list.len() / 2])
    };
    let g_max = measured_gas_list.last().copied();

    let (overall_conclusion, conclusion_rationale) = if incomplete_cnt > 0 {
        (
            "INCONCLUSIVE_MISSING_EVIDENCE".to_string(),
            format!(
                "{incomplete_cnt}/{} candidates lacked measured fork gas or fee data.",
                validated_entries.len()
            ),
        )
    } else if prof_0 == 0 && sweep_p0 == 0 {
        (
            "ROBUST_NEGATIVE_WITH_MEASURED_FORK_GAS_AND_SIGNED_TX_L1".to_string(),
            format!(
                "With actual compiled FlashArbExecutor fork-simulated gas (min={g_min:?}, p50={g_p50:?}, max={g_max:?}) and full signed EIP-1559 transaction L1 fees, 0/{} candidates and 0/{} loan-size sweep points are profitable even at 0 gwei priority fee.",
                validated_entries.len(),
                recalc_sweeps.len()
            ),
        )
    } else {
        (
            "POSITIVE_AT_MEASURED_FORK_GAS_REQUIRES_COMPETITION_CHECK".to_string(),
            format!(
                "{prof_0}/{} candidates profitable at measured gas & 0 gwei; {prof_ord_p50} at ordinary_p50; {prof_dex_p50} at dex_p50; {prof_001} at 0.001 gwei; sweep_p0={sweep_p0}/{}, sweep_p001={sweep_p001}/{}.",
                validated_entries.len(),
                recalc_sweeps.len(),
                recalc_sweeps.len(),
            ),
        )
    };

    let mut cmp = BTreeMap::new();
    cmp.insert(
        "phase_0_8_0_2_4_calldata_min_profit".to_string(),
        "placeholder 1 wei".to_string(),
    );
    cmp.insert(
        "phase_0_8_0_2_4_1_calldata_min_profit".to_string(),
        "production compute_min_onchain_profit_from_pct (MIN_NET_PROFIT_INR=1.0, USD_INR_RATE=85.0)".to_string(),
    );
    cmp.insert(
        "phase_0_8_0_2_4_l1_fee_input".to_string(),
        "ABI calldata only (452 bytes)".to_string(),
    );
    cmp.insert(
        "phase_0_8_0_2_4_1_l1_fee_input".to_string(),
        "Both ABI calldata only AND full signed EIP-1559 RLP envelope reported separately"
            .to_string(),
    );
    cmp.insert(
        "phase_0_8_0_2_4_gas_source".to_string(),
        "Assumed sensitivity grid (150k..=450k)".to_string(),
    );
    cmp.insert(
        "phase_0_8_0_2_4_1_gas_source".to_string(),
        format!(
            "Measured Anvil historical fork execution of actual FlashArbExecutor.sol (min={g_min:?}, p50={g_p50:?}, max={g_max:?})"
        ),
    );

    let report = Phase080241Report {
        chain_id: BASE_CHAIN_ID,
        from_block: prior.from_block,
        to_block: prior.to_block,
        prior_calibration_report: input_path.display().to_string(),
        rpc_url_redacted: redact_url(&rpc_url),
        executor_contract: "contracts/src/FlashArbExecutor.sol".to_string(),
        prod_min_net_profit_inr: PROD_MIN_NET_PROFIT_INR,
        prod_usd_inr_rate: PROD_USD_INR_RATE,
        anvil_version: anvil_ver,
        overall_conclusion,
        conclusion_rationale,
        total_candidates: validated_entries.len(),
        fork_diagnostic_1wei_succeeded: fork_diag_ok,
        fork_diagnostic_1wei_reverted: fork_diag_rev,
        fork_exact_prod_succeeded: fork_prod_ok,
        fork_exact_prod_reverted: fork_prod_rev,
        measured_gas_min: g_min,
        measured_gas_p50: g_p50,
        measured_gas_max: g_max,
        profitable_at_measured_gas_0_gwei: prof_0,
        profitable_at_measured_gas_ordinary_p50: prof_ord_p50,
        profitable_at_measured_gas_dex_p50: prof_dex_p50,
        profitable_at_measured_gas_0_001_gwei: prof_001,
        profitable_at_measured_gas_0_01_gwei: prof_01,
        incomplete_evidence_count: incomplete_cnt,
        sweep_total: recalc_sweeps.len(),
        sweep_profitable_at_0_gwei: sweep_p0,
        sweep_profitable_at_0_001_gwei: sweep_p001,
        priority_fee_breakdown: vec![ordinary_stats, dex_stats, multiswap_stats],
        comparison_vs_phase_0_8_0_2_4: cmp,
        limitations: vec![
            "Historical fork simulation executes FlashArbExecutor.executeArbitrageMulti at the end of the historical block state; it does not prove a live transaction would win block-position competition.".to_string(),
            "For USDC-borrowed routes, compute_min_onchain_profit_from_pct returns a WETH-wei threshold converted to 6-decimal USDC via the block's median pool quote.".to_string(),
            "Signed EIP-1559 envelope uses Anvil's public throwaway test key strictly in-memory for realistic RLP byte/signature length sizing (no real wallet, no funds, no mainnet broadcast).".to_string(),
            "Multi-swap transaction priority fees are classified via Swap event count (>=2) in eth_getBlockReceipts; categories with n < 20 are explicitly marked insufficient_sample=true.".to_string(),
            "Scope remains the 21 candidates (3 pools, 12 blocks) from window 75867624..=75868124.".to_string(),
        ],
        candidates: validated_entries,
        loan_size_sweeps: recalc_sweeps,
    };

    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(&output_path, serde_json::to_string_pretty(&report)?)?;
    println!(
        "Phase 0.8.0.2.4.1 complete: {} | diag_ok={}/{} prod_ok={}/{} | measured_gas min={:?} p50={:?} max={:?} | prof_0={} prof_ord_p50={} prof_dex_p50={} prof_0.001={} | sweep_0={}/{} | incomplete={}",
        report.overall_conclusion,
        report.fork_diagnostic_1wei_succeeded,
        report.total_candidates,
        report.fork_exact_prod_succeeded,
        report.total_candidates,
        report.measured_gas_min,
        report.measured_gas_p50,
        report.measured_gas_max,
        report.profitable_at_measured_gas_0_gwei,
        report.profitable_at_measured_gas_ordinary_p50,
        report.profitable_at_measured_gas_dex_p50,
        report.profitable_at_measured_gas_0_001_gwei,
        report.sweep_profitable_at_0_gwei,
        report.sweep_total,
        report.incomplete_evidence_count,
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_signed_eip1559_envelope_overhead_and_prod_min_profit() {
        let leg1 = SwapLegSpec {
            kind: DexKind::UniswapV3,
            router: Address::from_str(UNI_V3_SWAP_ROUTER_02).unwrap(),
            factory: Address::from_str("0x33128a8fc17869897dce68ed026d694621f6fdfd").unwrap(),
            fee_or_tick_spacing: 500,
            stable: false,
        };
        let leg2 = SwapLegSpec {
            kind: DexKind::AerodromeV2,
            router: Address::from_str(AERO_V2_ROUTER).unwrap(),
            factory: Address::from_str("0x420DD381b31aEf6683db6B902084cB0FFECe40Da").unwrap(),
            fee_or_tick_spacing: 0,
            stable: false,
        };
        let (min_prof, eth_inr) = compute_prod_min_profit_borrow_unit(
            "WETH",
            50_000_000_000_000_000,
            U256::ZERO,
            Some(1_591_801_700),
        )
        .unwrap();
        assert!(eth_inr > 100_000.0);
        assert!(min_prof > 1_000_000_000_000); // > 1e12 wei (~₹1)

        let cd = encode_execute_arbitrage_multi(
            Address::from_str(WETH_BASE).unwrap(),
            50_000_000_000_000_000,
            leg1,
            leg2,
            Address::from_str(USDC_BASE).unwrap(),
            U256::from(min_prof),
        )
        .unwrap();
        let raw = build_signed_eip1559_raw_tx(
            Address::from_str(UNI_V2_ROUTER).unwrap(),
            cd.clone(),
            450_000,
            15_000_000,
            1_000_000,
            1,
        )
        .unwrap();
        assert_eq!(cd.len(), 452);
        assert!(raw.len() > cd.len() + 90);
        assert_eq!(raw[0], 0x02); // EIP-1559 type byte
    }

    #[test]
    fn test_compute_net_and_verdict_fail_closed_and_insufficient_flag() {
        let (pre, post, v) = compute_net_and_verdict(
            "WETH",
            Some(1_224_054_526_163),
            Some(0),
            Some(700_000_000),
            Some(5_000_000),
            None, // missing measured gas must stay UNKNOWN
            0,
            None,
        );
        assert!(pre.is_none());
        assert!(post.is_none());
        assert_eq!(v, "UNKNOWN_INCOMPLETE_EVIDENCE");

        let mut tiny = vec![1_000u128, 2_000, 3_000];
        let stats = compute_cat_stats("TEST", &mut tiny, "note");
        assert!(stats.insufficient_sample);
        assert_eq!(stats.sample_count, 3);
    }
}
