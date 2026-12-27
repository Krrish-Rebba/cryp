use alloy::consensus::{SignableTransaction, TxEip1559, TxEnvelope};
use alloy::eips::eip2718::Encodable2718;
use alloy::eips::BlockId;
use alloy::network::TxSignerSync;
use alloy::primitives::{keccak256, Address, Bytes, TxKind, B256, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::signers::local::PrivateKeySigner;
use alloy::sol;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use shared::calldata::encode_execute_arbitrage_multi;
use shared::local_quoter::{quote_pool_local, LocalPoolParams};
use shared::opportunity_verifier::{compute_post_tax_net_wei, quote_leg_at_block, VerifiedSwapLeg};
use shared::pool_state::{fetch_pool_state_at_block, PoolId, PoolProtocol};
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
const EIP1967_IMPL_SLOT: &str =
    "0x360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc";
const ANVIL_THROW_AWAY_KEY: &str =
    "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
const ANVIL_DUMMY_EXEC_ADDR: &str = "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266";

sol! {
    #[sol(rpc)]
    interface IBalancerVaultMb4 {
        function getProtocolFeesCollector() external view returns (address);
    }

    #[sol(rpc)]
    interface IProtocolFeesCollectorMb4 {
        function getFlashLoanFeePercentage() external view returns (uint256);
    }

    #[sol(rpc)]
    interface IAeroCLFeeQuery4 {
        function fee() external view returns (uint24);
        function tickSpacing() external view returns (int24);
    }

    #[sol(rpc)]
    interface IAeroV2PoolQuery4 {
        function stable() external view returns (bool);
    }

    #[sol(rpc)]
    interface IAeroV2FactoryQuery4 {
        function getFee(address pool, bool stable) external view returns (uint256);
        function getPool(address tokenA, address tokenB, bool stable) external view returns (address);
    }

    #[sol(rpc)]
    interface IAeroCLFactoryQuery4 {
        function getPool(address tokenA, address tokenB, int24 tickSpacing) external view returns (address);
    }

    #[sol(rpc)]
    interface IUniV2FactoryQuery4 {
        function getPair(address tokenA, address tokenB) external view returns (address);
    }

    #[sol(rpc)]
    interface IUniV3FactoryQuery4 {
        function getPool(address tokenA, address tokenB, uint24 fee) external view returns (address);
    }

    #[sol(rpc)]
    interface ICommonPoolQuery4 {
        function token0() external view returns (address);
        function token1() external view returns (address);
        function factory() external view returns (address);
    }

    #[sol(rpc)]
    interface IUniV3FeeQuery4 {
        function fee() external view returns (uint24);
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
struct PoolIdentityRecord {
    block_number: u64,
    block_hash: String,
    pool: String,
    protocol: String,
    pair_label: String,
    runtime_code_hash: Option<String>,
    runtime_code_len_bytes: Option<usize>,
    is_eip1167_minimal_proxy: bool,
    proxy_implementation: Option<String>,
    eip1967_implementation: Option<String>,
    factory_expected: String,
    factory_onchain: Option<String>,
    factory_reverse_pool: Option<String>,
    token0_onchain: Option<String>,
    token1_onchain: Option<String>,
    config_check_label: String,
    config_check_ok: Option<bool>,
    code_hash_cohort_consistent: Option<bool>,
    /// "VERIFIED" | "NOT_YET_DEPLOYED" | "INVALID_BYTECODE" | "UNEXPECTED_BYTECODE"
    /// | "FACTORY_MISMATCH" | "TOKEN_MISMATCH" | "CONFIG_MISMATCH" | "RPC_LOOKUP_FAILED"
    status: String,
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct PoolIdentitySummary {
    total_checks: usize,
    verified_count: usize,
    not_yet_deployed_count: usize,
    invalid_bytecode_count: usize,
    unexpected_bytecode_count: usize,
    factory_mismatch_count: usize,
    token_mismatch_count: usize,
    config_mismatch_count: usize,
    rpc_lookup_failed_count: usize,
    eip1167_minimal_proxy_pools_detected: usize,
    eip1967_proxy_pools_detected: usize,
    distinct_runtime_code_hashes_by_protocol: BTreeMap<String, Vec<String>>,
    distinct_proxy_impls_by_protocol: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct HistoricalFeeRetrievalSummary {
    lookups_total: usize,
    lookups_ok: usize,
    lookups_unavailable: usize,
    fee_changed_from_snapshot_count: usize,
    by_protocol: BTreeMap<String, usize>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct AerodromeFeeParityRecord {
    window_label: String,
    block_number: u64,
    block_hash: String,
    pool: String,
    protocol: String,
    pair_label: String,
    zero_for_one: bool,
    amount_in_raw: String,
    registry_snapshot_fee: u32,
    historical_fee_value: Option<u32>,
    historical_fee_source: String,
    fee_changed_from_snapshot: Option<bool>,
    pool_identity_verified: bool,
    independent_amount_out_raw: Option<String>,
    rpc_amount_out_raw: Option<String>,
    abs_diff_wei: Option<String>,
    exact_match: bool,
    ticks_crossed: Option<u32>,
    /// "PARITY_EXACT_MATCH" | "PARITY_MISMATCH" | "PARITY_UNAVAILABLE"
    status: String,
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct FeeToQuoteParitySummary {
    checks_total: usize,
    exact_matches: usize,
    mismatches: usize,
    unavailable: usize,
    dynamic_fee_changes_observed_live: usize,
    by_protocol: BTreeMap<String, usize>,
    exact_matches_by_protocol: BTreeMap<String, usize>,
    note: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct ProviderAgreementSummary {
    primary_rpc_redacted: String,
    secondary_rpc_redacted: String,
    preserved_v3_historical_evidence: String,
    v4_secondary_checks_count: usize,
    v4_exact_matches: usize,
    v4_mismatches: usize,
    v4_failures: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct ExecutionEvidenceSummary {
    positive_gross_candidates_count: usize,
    cost_complete_candidates_count: usize,
    positive_net_0_gwei_count: usize,
    execution_simulated_candidates_count: usize,
    note: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CostFunnelResult {
    status: &'static str,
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
}

#[derive(Debug, Clone, Serialize)]
struct MultiBlockEvalV4Report {
    chain_id: u64,
    phase: String,
    registry_source: String,
    eligible_tokens_count: usize,
    excluded_unverified_tokens: Vec<String>,
    total_registry_pools: usize,
    total_eligible_routes: usize,
    windows_evaluated: Vec<WindowSummary>,
    pool_identity_summary: PoolIdentitySummary,
    historical_fee_retrieval_summary: HistoricalFeeRetrievalSummary,
    fee_to_quote_parity_summary: FeeToQuoteParitySummary,
    provider_agreement_summary: ProviderAgreementSummary,
    execution_evidence_summary: ExecutionEvidenceSummary,
    checked_arithmetic_note: String,
    limitations: Vec<String>,
    pool_identity_non_verified: Vec<PoolIdentityRecord>,
    aerodrome_fee_parity_records: Vec<AerodromeFeeParityRecord>,
}

fn is_token_strictly_eligible(t: &RegistryToken) -> bool {
    t.symbol_lookup_status == "OK"
        && t.symbol_matches_expected == Some(true)
        && t.balancer_balance_status == "OK"
}

fn decode_runtime_bytecode(
    code_res: Result<&str, &str>,
) -> Result<Vec<u8>, (&'static str, String)> {
    match code_res {
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed == "0x" || trimmed == "0x0" || trimmed.is_empty() {
                return Err(("NOT_YET_DEPLOYED", "empty bytecode".to_string()));
            }
            let Some(hex_body) = trimmed.strip_prefix("0x") else {
                return Err(("INVALID_BYTECODE", "missing 0x prefix".to_string()));
            };
            if hex_body.is_empty()
                || hex_body.len() % 2 != 0
                || !hex_body.chars().all(|c| c.is_ascii_hexdigit())
            {
                return (
                    "INVALID_BYTECODE",
                    "non-hex or odd-length bytecode".to_string(),
                )
                    .pipe_err();
            }
            let mut out = Vec::with_capacity(hex_body.len() / 2);
            let bytes = hex_body.as_bytes();
            for i in (0..bytes.len()).step_by(2) {
                let s = std::str::from_utf8(&bytes[i..i + 2]).unwrap();
                let b = u8::from_str_radix(s, 16)
                    .map_err(|e| ("INVALID_BYTECODE", format!("hex decode failed: {e}")))?;
                out.push(b);
            }
            Ok(out)
        }
        Err(msg) => Err(("RPC_LOOKUP_FAILED", msg.to_string())),
    }
}

trait PipeErr<T, E> {
    fn pipe_err(self) -> Result<T, E>;
}
impl<T, E> PipeErr<T, E> for E {
    fn pipe_err(self) -> Result<T, E> {
        Err(self)
    }
}

/// Detects standard EIP-1167 minimal proxy runtime bytecode (45 bytes):
/// `363d3d373d3d3d363d73 <20-byte-impl> 5af43d82803e903d91602b57fd5bf3`
fn detect_eip1167_proxy_impl(bytecode: &[u8]) -> Option<Address> {
    const PREFIX: [u8; 10] = [0x36, 0x3d, 0x3d, 0x37, 0x3d, 0x3d, 0x3d, 0x36, 0x3d, 0x73];
    const SUFFIX: [u8; 15] = [
        0x5a, 0xf4, 0x3d, 0x82, 0x80, 0x3e, 0x90, 0x3d, 0x91, 0x60, 0x2b, 0x57, 0xfd, 0x5b, 0xf3,
    ];
    if bytecode.len() == 45 && bytecode[..10] == PREFIX && bytecode[30..] == SUFFIX {
        Some(Address::from_slice(&bytecode[10..30]))
    } else {
        None
    }
}

/// Pure classifier for historical pool identity status (never labels a pool VERIFIED on code alone).
#[allow(clippy::too_many_arguments)]
fn classify_pool_identity_status(
    bytecode_err: Option<&'static str>,
    factory_match: bool,
    factory_reverse_match: bool,
    tokens_match: bool,
    config_ok: bool,
    cohort_consistent: bool,
) -> &'static str {
    if let Some(code_status) = bytecode_err {
        return code_status;
    }
    if !factory_match || !factory_reverse_match {
        return "FACTORY_MISMATCH";
    }
    if !tokens_match {
        return "TOKEN_MISMATCH";
    }
    if !config_ok {
        return "CONFIG_MISMATCH";
    }
    if !cohort_consistent {
        return "UNEXPECTED_BYTECODE";
    }
    "VERIFIED"
}

/// Checked-arithmetic representative EIP-1559 envelope builder (zero `saturating_add`).
fn build_representative_signed_envelope_checked(
    borrow_token: Address,
    inter_token: Address,
    loan_wei: u128,
    leg1: SwapLegSpec,
    leg2: SwapLegSpec,
    base_fee_wei: u128,
    gas_limit: u64,
) -> Result<Bytes> {
    let max_fee_per_gas = base_fee_wei
        .checked_add(10_000_000)
        .context("max_fee_per_gas arithmetic overflow")?;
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
        max_fee_per_gas,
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

#[allow(dead_code)]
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

fn parse_protocol(s: &str) -> Result<PoolProtocol> {
    match s {
        "UniswapV2" => Ok(PoolProtocol::UniswapV2),
        "UniswapV3" => Ok(PoolProtocol::UniswapV3),
        "AerodromeV2" => Ok(PoolProtocol::AerodromeV2),
        "AerodromeCL" => Ok(PoolProtocol::AerodromeCL),
        other => bail!("Unsupported protocol {other}"),
    }
}

#[allow(dead_code)]
fn to_dex_kind(p: PoolProtocol) -> DexKind {
    match p {
        PoolProtocol::UniswapV2 => DexKind::UniswapV2,
        PoolProtocol::UniswapV3 => DexKind::UniswapV3,
        PoolProtocol::AerodromeV2 => DexKind::AerodromeV2,
        PoolProtocol::AerodromeCL => DexKind::AerodromeCL,
    }
}

fn default_loan_for_symbol_checked(symbol: &str, decimals: u8) -> Result<u128> {
    match symbol {
        "WETH" => Ok(10_000_000_000_000_000),    // 0.01 WETH
        "USDC" | "USDbC" => Ok(25_000_000),      // 25 USD
        "DAI" => Ok(25_000_000_000_000_000_000), // 25 DAI
        "cbBTC" => Ok(50_000),                   // 0.0005 cbBTC
        _ => {
            let scale = 10u128
                .checked_pow(decimals as u32)
                .context("default loan scale overflow")?;
            Ok(scale / 10)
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
    let mut output = PathBuf::from("reports/phase_0_8_0_2_6_3_pool_identity_and_fee_parity.json");
    let mut parity_pools_per_proto = 3usize;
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
            "--parity-pools-per-proto" => {
                i += 1;
                parity_pools_per_proto =
                    args.get(i).context("--parity-pools-per-proto")?.parse()?;
            }
            other => bail!("Unknown arg: {other}"),
        }
        i += 1;
    }
    Ok((primary, secondary, registry, output, parity_pools_per_proto))
}

fn pool_to_verified_leg(p: &RegistryPool) -> Result<VerifiedSwapLeg> {
    let protocol = parse_protocol(&p.protocol)?;
    Ok(VerifiedSwapLeg {
        pool: Address::from_str(&p.pool)?,
        protocol,
        factory: Address::from_str(&p.factory)?,
        router_or_quoter: Address::from_str(&p.router_or_quoter)?,
        fee_or_tick_spacing: p.fee_or_tick_spacing,
        stable: p.stable,
    })
}

#[tokio::main]
async fn main() -> Result<()> {
    let (primary_rpc, secondary_rpc, registry_path, output_path, parity_pools_per_proto) =
        parse_args()?;
    let raw = std::fs::read_to_string(&registry_path)?;
    let reg: RegistryReport = serde_json::from_str(&raw)?;

    let primary_provider = ProviderBuilder::new().on_http(primary_rpc.parse()?);
    let _secondary_provider = ProviderBuilder::new().on_http(secondary_rpc.parse()?);
    let _oracle = IGasPriceOracleCost::new(
        Address::from_str(BASE_GAS_PRICE_ORACLE_ADDRESS)?,
        &primary_provider,
    );
    let vault = IBalancerVaultMb4::new(Address::from_str(BALANCER_V2_VAULT)?, &primary_provider);
    let aero_v2_fac =
        IAeroV2FactoryQuery4::new(Address::from_str(AERO_V2_FACTORY)?, &primary_provider);
    let max_retries = 5usize;

    // 1. Strict token eligibility gate.
    let mut token_addrs: HashMap<String, Address> = HashMap::new();
    let mut token_decs: HashMap<String, u8> = HashMap::new();
    let mut borrowable: BTreeSet<String> = BTreeSet::new();
    let mut excluded_unverified_tokens: Vec<String> = Vec::new();
    for t in &reg.tokens {
        if is_token_strictly_eligible(t) {
            token_addrs.insert(t.expected_symbol.clone(), Address::from_str(&t.address)?);
            token_decs.insert(t.expected_symbol.clone(), t.decimals);
            if t.borrowable_from_balancer {
                borrowable.insert(t.expected_symbol.clone());
            }
        } else {
            excluded_unverified_tokens.push(t.expected_symbol.clone());
        }
    }

    let eligible_pools: Vec<RegistryPool> = reg
        .validated_pools
        .iter()
        .filter(|p| {
            token_addrs.contains_key(&p.token0_symbol) && token_addrs.contains_key(&p.token1_symbol)
        })
        .cloned()
        .collect();

    // Count eligible directional routes for parity with v3 context.
    let mut pools_by_pair: HashMap<String, Vec<&RegistryPool>> = HashMap::new();
    for p in &eligible_pools {
        pools_by_pair
            .entry(p.pair_label.clone())
            .or_default()
            .push(p);
    }
    let mut total_eligible_routes = 0usize;
    for plist in pools_by_pair.values() {
        for p1 in plist {
            for p2 in plist {
                if p1.pool == p2.pool {
                    continue;
                }
                if borrowable.contains(&p1.token0_symbol) {
                    total_eligible_routes += 1;
                }
                if borrowable.contains(&p1.token1_symbol) {
                    total_eligible_routes += 1;
                }
            }
        }
    }

    let windows: Vec<(&str, u64)> = vec![
        (
            "early_window_minus_2000",
            reg.snapshot_block.checked_sub(2000).context("underflow")?,
        ),
        (
            "middle_window_minus_1000",
            reg.snapshot_block.checked_sub(1000).context("underflow")?,
        ),
        ("late_window_snapshot", reg.snapshot_block),
    ];

    let mut window_summaries: Vec<WindowSummary> = Vec::new();
    let mut all_identity_records: Vec<PoolIdentityRecord> = Vec::new();
    let mut distinct_hashes_by_proto: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut distinct_proxy_impls_by_proto: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut eip1167_count = 0usize;
    let mut eip1967_count = 0usize;

    // Select representative AerodromeV2 (including stable if available) and AerodromeCL pools for fee-to-quote parity.
    let mut aero_v2_parity_pools: Vec<RegistryPool> = Vec::new();
    let mut aero_cl_parity_pools: Vec<RegistryPool> = Vec::new();
    if let Some(stable_p) = eligible_pools
        .iter()
        .find(|p| p.protocol == "AerodromeV2" && p.stable)
    {
        aero_v2_parity_pools.push(stable_p.clone());
    }
    for p in eligible_pools
        .iter()
        .filter(|p| p.protocol == "AerodromeV2")
    {
        if aero_v2_parity_pools.len() >= parity_pools_per_proto {
            break;
        }
        if !aero_v2_parity_pools.iter().any(|x| x.pool == p.pool) {
            aero_v2_parity_pools.push(p.clone());
        }
    }
    for p in eligible_pools
        .iter()
        .filter(|p| p.protocol == "AerodromeCL")
    {
        if aero_cl_parity_pools.len() >= parity_pools_per_proto {
            break;
        }
        aero_cl_parity_pools.push(p.clone());
    }

    let mut hist_fee_total = 0usize;
    let mut hist_fee_ok = 0usize;
    let mut hist_fee_unavail = 0usize;
    let mut hist_fee_changed = 0usize;
    let mut hist_fee_by_proto: BTreeMap<String, usize> = BTreeMap::new();
    let mut parity_records: Vec<AerodromeFeeParityRecord> = Vec::new();
    let eip1967_slot_b256 = B256::from_str(EIP1967_IMPL_SLOT)?;

    for (wlabel, bnum) in &windows {
        let block_json: serde_json::Value = retry_rpc(max_retries, "mb4_get_block", || async {
            primary_provider
                .raw_request(
                    "eth_getBlockByNumber".into(),
                    serde_json::json!([format!("0x{bnum:x}"), false]),
                )
                .await
                .map_err(Into::into)
        })
        .await?;
        let bhash_str = block_json
            .get("hash")
            .and_then(|v| v.as_str())
            .context("missing block hash")?
            .to_string();
        let bhash = B256::from_str(&bhash_str)?;
        let bid = BlockId::Hash(bhash.into());
        let base_fee_opt = block_json
            .get("baseFeePerGas")
            .and_then(|v| v.as_str())
            .and_then(|s| u128::from_str_radix(s.trim_start_matches("0x"), 16).ok());

        let (bal_status, bal_fee_opt, bal_err) =
            match retry_rpc(max_retries, "mb4_bal_collector", || async {
                Ok(vault.getProtocolFeesCollector().block(bid).call().await?._0)
            })
            .await
            {
                Ok(collector) => {
                    let fc = IProtocolFeesCollectorMb4::new(collector, &primary_provider);
                    match retry_rpc(max_retries, "mb4_bal_fee", || async {
                        Ok(fc.getFlashLoanFeePercentage().block(bid).call().await?._0)
                    })
                    .await
                    {
                        Ok(v) => ("OK".to_string(), Some(v), None),
                        Err(e) => ("UNAVAILABLE".to_string(), None, Some(e.to_string())),
                    }
                }
                Err(e) => ("UNAVAILABLE".to_string(), None, Some(e.to_string())),
            };

        window_summaries.push(WindowSummary {
            window_label: wlabel.to_string(),
            block_number: *bnum,
            block_hash: bhash_str.clone(),
            base_fee_per_gas_wei: base_fee_opt,
            balancer_fee_status: bal_status,
            balancer_fee_pct_e18: bal_fee_opt.map(|v| v.to_string()),
            balancer_fee_error: bal_err,
        });

        // A1. Batched eth_getCode for ALL 92 registry pools at exact blockHash.
        let mut code_map: HashMap<String, Result<String, String>> = HashMap::new();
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
                        match w.await {
                            Ok(code) => {
                                code_map.insert(p.pool.clone(), Ok(code));
                            }
                            Err(e) => {
                                code_map.insert(p.pool.clone(), Err(e.to_string()));
                            }
                        }
                    }
                }
                Err(e) => {
                    for p in chunk {
                        code_map.insert(p.pool.clone(), Err(e.to_string()));
                    }
                }
            }
        }

        // A2. On-chain identity verification for ALL 92 registry pools at exact blockHash.
        // We compute code hash & proxy impl for every pool first, then determine cohort consistency per protocol.
        let mut window_records: Vec<(
            PoolIdentityRecord,
            bool,
            bool,
            bool,
            bool,
            Option<&'static str>,
        )> = Vec::new();
        let mut proto_verified_hashes: HashMap<String, BTreeMap<String, usize>> = HashMap::new();
        let mut proto_verified_impls: HashMap<String, BTreeMap<String, usize>> = HashMap::new();

        for p in &eligible_pools {
            let p_addr = Address::from_str(&p.pool)?;
            let expected_fac = Address::from_str(&p.factory)?;
            let expected_t0 = token_addrs[&p.token0_symbol];
            let expected_t1 = token_addrs[&p.token1_symbol];
            let raw_code_res = code_map
                .get(&p.pool)
                .map(|r| r.as_deref().map_err(|s| s.as_str()))
                .unwrap_or(Err("missing from code_map"));

            let decoded = decode_runtime_bytecode(raw_code_res);
            let (runtime_code_hash, runtime_code_len_bytes, is_eip1167, proxy_impl_opt, bc_err) =
                match decoded {
                    Ok(bytes) => {
                        let h = format!("{:#x}", keccak256(&bytes));
                        let pimpl = detect_eip1167_proxy_impl(&bytes);
                        let len = bytes.len();
                        (Some(h), Some(len), pimpl.is_some(), pimpl, None)
                    }
                    Err((st, _msg)) => (None, None, false, None, Some(st)),
                };

            let mut eip1967_impl_opt: Option<String> = None;
            if bc_err.is_none() && !is_eip1167 {
                // Only inspect EIP-1967 slot if code is nonempty and not already EIP-1167.
                if let Ok(slot_val) = retry_rpc(3, "mb4_eip1967_slot", || async {
                    Ok(primary_provider
                        .get_storage_at(p_addr, eip1967_slot_b256.into())
                        .block_id(bid)
                        .await?)
                })
                .await
                {
                    if !slot_val.is_zero() {
                        let impl_addr = Address::from_slice(&slot_val.to_be_bytes::<32>()[12..32]);
                        eip1967_impl_opt = Some(format!("{impl_addr:#x}"));
                    }
                }
            }

            if is_eip1167 {
                eip1167_count += 1;
            }
            if eip1967_impl_opt.is_some() {
                eip1967_count += 1;
            }

            // If bytecode check already failed, skip contract calls and fail closed.
            if let Some(st) = bc_err {
                let err_msg = match raw_code_res {
                    Err(s) => Some(s.to_string()),
                    _ => None,
                };
                window_records.push((
                    PoolIdentityRecord {
                        block_number: *bnum,
                        block_hash: bhash_str.clone(),
                        pool: p.pool.clone(),
                        protocol: p.protocol.clone(),
                        pair_label: p.pair_label.clone(),
                        runtime_code_hash,
                        runtime_code_len_bytes,
                        is_eip1167_minimal_proxy: is_eip1167,
                        proxy_implementation: proxy_impl_opt.map(|a| format!("{a:#x}")),
                        eip1967_implementation: eip1967_impl_opt,
                        factory_expected: p.factory.clone(),
                        factory_onchain: None,
                        factory_reverse_pool: None,
                        token0_onchain: None,
                        token1_onchain: None,
                        config_check_label: "skipped_due_to_bytecode".to_string(),
                        config_check_ok: None,
                        code_hash_cohort_consistent: None,
                        status: st.to_string(),
                        error: err_msg,
                    },
                    false,
                    false,
                    false,
                    false,
                    Some(st),
                ));
                continue;
            }

            // Query common pool identity: factory(), token0(), token1().
            let common = ICommonPoolQuery4::new(p_addr, &primary_provider);
            let fac_res = retry_rpc(max_retries, "mb4_pool_factory", || async {
                Ok(common.factory().block(bid).call().await?._0)
            })
            .await;
            let t0_res = retry_rpc(max_retries, "mb4_pool_t0", || async {
                Ok(common.token0().block(bid).call().await?._0)
            })
            .await;
            let t1_res = retry_rpc(max_retries, "mb4_pool_t1", || async {
                Ok(common.token1().block(bid).call().await?._0)
            })
            .await;

            // Reverse factory-to-pool lookup + protocol-specific config check.
            let rev_res: Result<Address> = match p.protocol.as_str() {
                "UniswapV2" => {
                    let fac = IUniV2FactoryQuery4::new(expected_fac, &primary_provider);
                    retry_rpc(max_retries, "mb4_univ2_getpair", || async {
                        Ok(fac
                            .getPair(expected_t0, expected_t1)
                            .block(bid)
                            .call()
                            .await?
                            ._0)
                    })
                    .await
                }
                "UniswapV3" => {
                    let fac = IUniV3FactoryQuery4::new(expected_fac, &primary_provider);
                    let fee_u24 = alloy::primitives::aliases::U24::try_from(
                        u32::try_from(p.fee_or_tick_spacing).unwrap_or(0),
                    )?;
                    retry_rpc(max_retries, "mb4_univ3_getpool", || async {
                        Ok(fac
                            .getPool(expected_t0, expected_t1, fee_u24)
                            .block(bid)
                            .call()
                            .await?
                            ._0)
                    })
                    .await
                }
                "AerodromeV2" => {
                    let fac = IAeroV2FactoryQuery4::new(expected_fac, &primary_provider);
                    retry_rpc(max_retries, "mb4_aerov2_getpool", || async {
                        Ok(fac
                            .getPool(expected_t0, expected_t1, p.stable)
                            .block(bid)
                            .call()
                            .await?
                            ._0)
                    })
                    .await
                }
                "AerodromeCL" => {
                    let fac = IAeroCLFactoryQuery4::new(expected_fac, &primary_provider);
                    let ts_i24 =
                        alloy::primitives::Signed::<24, 1>::try_from(p.fee_or_tick_spacing)?;
                    retry_rpc(max_retries, "mb4_aerocl_getpool", || async {
                        Ok(fac
                            .getPool(expected_t0, expected_t1, ts_i24)
                            .block(bid)
                            .call()
                            .await?
                            ._0)
                    })
                    .await
                }
                other => Err(anyhow::anyhow!("unknown protocol {other}")),
            };

            let (cfg_label, cfg_res): (&'static str, Result<bool>) = match p.protocol.as_str() {
                "UniswapV2" => ("univ2_static_30bps_immutable", Ok(true)),
                "UniswapV3" => {
                    let q = IUniV3FeeQuery4::new(p_addr, &primary_provider);
                    let expected_fee = u32::try_from(p.fee_or_tick_spacing).unwrap_or(0);
                    let r = retry_rpc(max_retries, "mb4_univ3_fee", || async {
                        Ok(q.fee().block(bid).call().await?._0.to::<u32>())
                    })
                    .await
                    .map(|onchain| onchain == expected_fee);
                    ("univ3_fee_tier_eq_registry", r)
                }
                "AerodromeV2" => {
                    let q = IAeroV2PoolQuery4::new(p_addr, &primary_provider);
                    let r = retry_rpc(max_retries, "mb4_aerov2_stable", || async {
                        Ok(q.stable().block(bid).call().await?._0)
                    })
                    .await
                    .map(|onchain| onchain == p.stable);
                    ("aerov2_stable_eq_registry", r)
                }
                "AerodromeCL" => {
                    let q = IAeroCLFeeQuery4::new(p_addr, &primary_provider);
                    let r = retry_rpc(max_retries, "mb4_aerocl_ts", || async {
                        let ts = q.tickSpacing().block(bid).call().await?._0;
                        Ok(i32::try_from(ts).unwrap_or(i32::MIN))
                    })
                    .await
                    .map(|onchain| onchain == p.fee_or_tick_spacing);
                    ("aerocl_tick_spacing_eq_registry", r)
                }
                _ => ("unknown", Ok(false)),
            };

            if fac_res.is_err()
                || t0_res.is_err()
                || t1_res.is_err()
                || rev_res.is_err()
                || cfg_res.is_err()
            {
                let err_msg = format!(
                    "fac={:?} t0={:?} t1={:?} rev={:?} cfg={:?}",
                    fac_res.as_ref().err(),
                    t0_res.as_ref().err(),
                    t1_res.as_ref().err(),
                    rev_res.as_ref().err(),
                    cfg_res.as_ref().err(),
                );
                window_records.push((
                    PoolIdentityRecord {
                        block_number: *bnum,
                        block_hash: bhash_str.clone(),
                        pool: p.pool.clone(),
                        protocol: p.protocol.clone(),
                        pair_label: p.pair_label.clone(),
                        runtime_code_hash,
                        runtime_code_len_bytes,
                        is_eip1167_minimal_proxy: is_eip1167,
                        proxy_implementation: proxy_impl_opt.map(|a| format!("{a:#x}")),
                        eip1967_implementation: eip1967_impl_opt,
                        factory_expected: p.factory.clone(),
                        factory_onchain: fac_res.ok().map(|a| format!("{a:#x}")),
                        factory_reverse_pool: rev_res.ok().map(|a| format!("{a:#x}")),
                        token0_onchain: t0_res.ok().map(|a| format!("{a:#x}")),
                        token1_onchain: t1_res.ok().map(|a| format!("{a:#x}")),
                        config_check_label: cfg_label.to_string(),
                        config_check_ok: cfg_res.ok(),
                        code_hash_cohort_consistent: None,
                        status: "RPC_LOOKUP_FAILED".to_string(),
                        error: Some(err_msg),
                    },
                    false,
                    false,
                    false,
                    false,
                    Some("RPC_LOOKUP_FAILED"),
                ));
                continue;
            }

            let fac_on = fac_res.unwrap();
            let t0_on = t0_res.unwrap();
            let t1_on = t1_res.unwrap();
            let rev_on = rev_res.unwrap();
            let cfg_ok = cfg_res.unwrap();

            let fac_match = fac_on == expected_fac;
            let rev_match = rev_on == p_addr;
            let tokens_match = t0_on == expected_t0 && t1_on == expected_t1;

            if fac_match && rev_match && tokens_match && cfg_ok {
                if let Some(ref h) = runtime_code_hash {
                    *proto_verified_hashes
                        .entry(p.protocol.clone())
                        .or_default()
                        .entry(h.clone())
                        .or_default() += 1;
                    distinct_hashes_by_proto
                        .entry(p.protocol.clone())
                        .or_default()
                        .insert(h.clone());
                }
                if let Some(impl_a) = proxy_impl_opt {
                    let s = format!("{impl_a:#x}");
                    *proto_verified_impls
                        .entry(p.protocol.clone())
                        .or_default()
                        .entry(s.clone())
                        .or_default() += 1;
                    distinct_proxy_impls_by_proto
                        .entry(p.protocol.clone())
                        .or_default()
                        .insert(s);
                } else if let Some(ref s) = eip1967_impl_opt {
                    distinct_proxy_impls_by_proto
                        .entry(p.protocol.clone())
                        .or_default()
                        .insert(s.clone());
                }
            }

            window_records.push((
                PoolIdentityRecord {
                    block_number: *bnum,
                    block_hash: bhash_str.clone(),
                    pool: p.pool.clone(),
                    protocol: p.protocol.clone(),
                    pair_label: p.pair_label.clone(),
                    runtime_code_hash,
                    runtime_code_len_bytes,
                    is_eip1167_minimal_proxy: is_eip1167,
                    proxy_implementation: proxy_impl_opt.map(|a| format!("{a:#x}")),
                    eip1967_implementation: eip1967_impl_opt,
                    factory_expected: p.factory.clone(),
                    factory_onchain: Some(format!("{fac_on:#x}")),
                    factory_reverse_pool: Some(format!("{rev_on:#x}")),
                    token0_onchain: Some(format!("{t0_on:#x}")),
                    token1_onchain: Some(format!("{t1_on:#x}")),
                    config_check_label: cfg_label.to_string(),
                    config_check_ok: Some(cfg_ok),
                    code_hash_cohort_consistent: None,
                    status: String::new(),
                    error: None,
                },
                fac_match,
                rev_match,
                tokens_match,
                cfg_ok,
                None,
            ));
        }

        // Compute dominant runtime code hash / proxy implementation per protocol cohort.
        let mut dominant_hash: HashMap<String, String> = HashMap::new();
        for (proto, counts) in &proto_verified_hashes {
            if let Some((h, _)) = counts.iter().max_by_key(|(_, c)| *c) {
                dominant_hash.insert(proto.clone(), h.clone());
            }
        }
        let mut dominant_impl: HashMap<String, String> = HashMap::new();
        for (proto, counts) in &proto_verified_impls {
            if let Some((im, _)) = counts.iter().max_by_key(|(_, c)| *c) {
                dominant_impl.insert(proto.clone(), im.clone());
            }
        }

        let mut verified_in_window: HashMap<String, bool> = HashMap::new();
        for (mut rec, fac_m, rev_m, tok_m, cfg_ok, bc_err) in window_records {
            if bc_err.is_none() {
                let consistent = if rec.is_eip1167_minimal_proxy {
                    match (
                        dominant_impl.get(&rec.protocol),
                        rec.proxy_implementation.as_ref(),
                    ) {
                        (Some(dom), Some(cur)) => dom == cur,
                        _ => false,
                    }
                } else {
                    match (
                        dominant_hash.get(&rec.protocol),
                        rec.runtime_code_hash.as_ref(),
                    ) {
                        (Some(dom), Some(cur)) => dom == cur,
                        _ => false,
                    }
                };
                rec.code_hash_cohort_consistent = Some(consistent);
                let st =
                    classify_pool_identity_status(None, fac_m, rev_m, tok_m, cfg_ok, consistent);
                rec.status = st.to_string();
                if st == "VERIFIED" {
                    verified_in_window.insert(rec.pool.clone(), true);
                }
            }
            all_identity_records.push(rec);
        }

        // B. Direct Aerodrome historical fee-to-quote parity (independent local quoter vs quote_leg_at_block).
        let parity_targets: Vec<&RegistryPool> = aero_v2_parity_pools
            .iter()
            .chain(aero_cl_parity_pools.iter())
            .collect();

        for p in parity_targets {
            hist_fee_total += 1;
            let p_addr = Address::from_str(&p.pool)?;
            let proto = parse_protocol(&p.protocol)?;
            let t0 = token_addrs[&p.token0_symbol];
            let t1 = token_addrs[&p.token1_symbol];
            let d0 = token_decs[&p.token0_symbol];
            let d1 = token_decs[&p.token1_symbol];
            let id_verified = *verified_in_window.get(&p.pool).unwrap_or(&false);

            let (zero_for_one, tin, tout, borrow_sym, borrow_dec) =
                if borrowable.contains(&p.token0_symbol) {
                    (true, t0, t1, p.token0_symbol.as_str(), d0)
                } else if borrowable.contains(&p.token1_symbol) {
                    (false, t1, t0, p.token1_symbol.as_str(), d1)
                } else {
                    (true, t0, t1, p.token0_symbol.as_str(), d0)
                };
            let amount_in = default_loan_for_symbol_checked(borrow_sym, borrow_dec)?;

            // 1) Query historical mutable fee at exact blockHash.
            let (fee_src, fee_res): (&'static str, Result<u32>) = match proto {
                PoolProtocol::AerodromeCL => {
                    let q = IAeroCLFeeQuery4::new(p_addr, &primary_provider);
                    (
                        "AERODROME_CL_POOL_FEE_AT_BLOCK_HASH",
                        retry_rpc(max_retries, "mb4_parity_aerocl_fee", || async {
                            Ok(q.fee().block(bid).call().await?._0.to::<u32>())
                        })
                        .await,
                    )
                }
                PoolProtocol::AerodromeV2 => (
                    "AERODROME_V2_FACTORY_GETFEE_AT_BLOCK_HASH",
                    retry_rpc(max_retries, "mb4_parity_aerov2_fee", || async {
                        let f = aero_v2_fac
                            .getFee(p_addr, p.stable)
                            .block(bid)
                            .call()
                            .await?
                            ._0;
                        u32::try_from(f).map_err(|_| anyhow::anyhow!("fee overflows u32"))
                    })
                    .await,
                ),
                _ => unreachable!(),
            };

            let hist_fee_opt = match fee_res {
                Ok(f) => {
                    hist_fee_ok += 1;
                    *hist_fee_by_proto.entry(p.protocol.clone()).or_default() += 1;
                    Some(f)
                }
                Err(e) => {
                    hist_fee_unavail += 1;
                    parity_records.push(AerodromeFeeParityRecord {
                        window_label: wlabel.to_string(),
                        block_number: *bnum,
                        block_hash: bhash_str.clone(),
                        pool: p.pool.clone(),
                        protocol: p.protocol.clone(),
                        pair_label: p.pair_label.clone(),
                        zero_for_one,
                        amount_in_raw: amount_in.to_string(),
                        registry_snapshot_fee: p.effective_fee_bps_or_pips,
                        historical_fee_value: None,
                        historical_fee_source: fee_src.to_string(),
                        fee_changed_from_snapshot: None,
                        pool_identity_verified: id_verified,
                        independent_amount_out_raw: None,
                        rpc_amount_out_raw: None,
                        abs_diff_wei: None,
                        exact_match: false,
                        ticks_crossed: None,
                        status: "PARITY_UNAVAILABLE".to_string(),
                        error: Some(format!("historical fee lookup failed: {e}")),
                    });
                    continue;
                }
            };
            let hist_fee = hist_fee_opt.unwrap();
            let changed = hist_fee != p.effective_fee_bps_or_pips;
            if changed {
                hist_fee_changed += 1;
            }

            if !id_verified {
                parity_records.push(AerodromeFeeParityRecord {
                    window_label: wlabel.to_string(),
                    block_number: *bnum,
                    block_hash: bhash_str.clone(),
                    pool: p.pool.clone(),
                    protocol: p.protocol.clone(),
                    pair_label: p.pair_label.clone(),
                    zero_for_one,
                    amount_in_raw: amount_in.to_string(),
                    registry_snapshot_fee: p.effective_fee_bps_or_pips,
                    historical_fee_value: Some(hist_fee),
                    historical_fee_source: fee_src.to_string(),
                    fee_changed_from_snapshot: Some(changed),
                    pool_identity_verified: false,
                    independent_amount_out_raw: None,
                    rpc_amount_out_raw: None,
                    abs_diff_wei: None,
                    exact_match: false,
                    ticks_crossed: None,
                    status: "PARITY_UNAVAILABLE".to_string(),
                    error: Some("pool identity was not VERIFIED at blockHash".to_string()),
                });
                continue;
            }

            // 2) Fetch historical pool state at exact blockHash & run independent local quoter.
            let pool_id = PoolId {
                chain_id: BASE_CHAIN_ID,
                address: p_addr,
                protocol: proto,
                token0: t0,
                token1: t1,
                fee_bps: if proto == PoolProtocol::AerodromeV2 {
                    Some(hist_fee)
                } else {
                    None
                },
                fee_tier: None,
                stable: if proto == PoolProtocol::AerodromeV2 {
                    Some(p.stable)
                } else {
                    None
                },
                tick_spacing: if proto == PoolProtocol::AerodromeCL {
                    Some(p.fee_or_tick_spacing)
                } else {
                    None
                },
            };
            let state_res = retry_rpc(max_retries, "mb4_fetch_pool_state", || async {
                fetch_pool_state_at_block(&primary_provider, &pool_id, bid).await
            })
            .await;
            let state = match state_res {
                Ok(s) => s,
                Err(e) => {
                    parity_records.push(AerodromeFeeParityRecord {
                        window_label: wlabel.to_string(),
                        block_number: *bnum,
                        block_hash: bhash_str.clone(),
                        pool: p.pool.clone(),
                        protocol: p.protocol.clone(),
                        pair_label: p.pair_label.clone(),
                        zero_for_one,
                        amount_in_raw: amount_in.to_string(),
                        registry_snapshot_fee: p.effective_fee_bps_or_pips,
                        historical_fee_value: Some(hist_fee),
                        historical_fee_source: fee_src.to_string(),
                        fee_changed_from_snapshot: Some(changed),
                        pool_identity_verified: true,
                        independent_amount_out_raw: None,
                        rpc_amount_out_raw: None,
                        abs_diff_wei: None,
                        exact_match: false,
                        ticks_crossed: None,
                        status: "PARITY_UNAVAILABLE".to_string(),
                        error: Some(format!("fetch_pool_state_at_block failed: {e}")),
                    });
                    continue;
                }
            };

            let params = LocalPoolParams {
                token0: t0,
                token1: t1,
                decimals0: d0,
                decimals1: d1,
                fee_bps_or_pips: hist_fee,
            };
            let local_res = quote_pool_local(&state, &params, zero_for_one, amount_in);
            let leg = pool_to_verified_leg(p)?;
            let rpc_res = retry_rpc(max_retries, "mb4_parity_rpc_quote", || async {
                quote_leg_at_block(&primary_provider, &leg, tin, tout, amount_in, bid).await
            })
            .await;

            match (local_res, rpc_res) {
                (Ok(loc), Ok(rpc_out)) => {
                    let diff = loc.amount_out.abs_diff(rpc_out);
                    let matched = diff == 0;
                    parity_records.push(AerodromeFeeParityRecord {
                        window_label: wlabel.to_string(),
                        block_number: *bnum,
                        block_hash: bhash_str.clone(),
                        pool: p.pool.clone(),
                        protocol: p.protocol.clone(),
                        pair_label: p.pair_label.clone(),
                        zero_for_one,
                        amount_in_raw: amount_in.to_string(),
                        registry_snapshot_fee: p.effective_fee_bps_or_pips,
                        historical_fee_value: Some(hist_fee),
                        historical_fee_source: fee_src.to_string(),
                        fee_changed_from_snapshot: Some(changed),
                        pool_identity_verified: true,
                        independent_amount_out_raw: Some(loc.amount_out.to_string()),
                        rpc_amount_out_raw: Some(rpc_out.to_string()),
                        abs_diff_wei: Some(diff.to_string()),
                        exact_match: matched,
                        ticks_crossed: Some(loc.ticks_crossed),
                        status: if matched {
                            "PARITY_EXACT_MATCH"
                        } else {
                            "PARITY_MISMATCH"
                        }
                        .to_string(),
                        error: None,
                    });
                }
                (le, re) => {
                    parity_records.push(AerodromeFeeParityRecord {
                        window_label: wlabel.to_string(),
                        block_number: *bnum,
                        block_hash: bhash_str.clone(),
                        pool: p.pool.clone(),
                        protocol: p.protocol.clone(),
                        pair_label: p.pair_label.clone(),
                        zero_for_one,
                        amount_in_raw: amount_in.to_string(),
                        registry_snapshot_fee: p.effective_fee_bps_or_pips,
                        historical_fee_value: Some(hist_fee),
                        historical_fee_source: fee_src.to_string(),
                        fee_changed_from_snapshot: Some(changed),
                        pool_identity_verified: true,
                        independent_amount_out_raw: le
                            .as_ref()
                            .ok()
                            .map(|l| l.amount_out.to_string()),
                        rpc_amount_out_raw: re.as_ref().ok().map(|v| v.to_string()),
                        abs_diff_wei: None,
                        exact_match: false,
                        ticks_crossed: le.as_ref().ok().map(|l| l.ticks_crossed),
                        status: "PARITY_UNAVAILABLE".to_string(),
                        error: Some(format!("local={:?} rpc={:?}", le.err(), re.err())),
                    });
                }
            }
        }
    }

    // Aggregate Pool Identity Summary.
    let mut id_sum = PoolIdentitySummary {
        total_checks: all_identity_records.len(),
        verified_count: 0,
        not_yet_deployed_count: 0,
        invalid_bytecode_count: 0,
        unexpected_bytecode_count: 0,
        factory_mismatch_count: 0,
        token_mismatch_count: 0,
        config_mismatch_count: 0,
        rpc_lookup_failed_count: 0,
        eip1167_minimal_proxy_pools_detected: eip1167_count,
        eip1967_proxy_pools_detected: eip1967_count,
        distinct_runtime_code_hashes_by_protocol: distinct_hashes_by_proto
            .into_iter()
            .map(|(k, v)| (k, v.into_iter().collect()))
            .collect(),
        distinct_proxy_impls_by_protocol: distinct_proxy_impls_by_proto
            .into_iter()
            .map(|(k, v)| (k, v.into_iter().collect()))
            .collect(),
    };
    let mut non_verified = Vec::new();
    for r in &all_identity_records {
        match r.status.as_str() {
            "VERIFIED" => id_sum.verified_count += 1,
            "NOT_YET_DEPLOYED" => id_sum.not_yet_deployed_count += 1,
            "INVALID_BYTECODE" => id_sum.invalid_bytecode_count += 1,
            "UNEXPECTED_BYTECODE" => id_sum.unexpected_bytecode_count += 1,
            "FACTORY_MISMATCH" => id_sum.factory_mismatch_count += 1,
            "TOKEN_MISMATCH" => id_sum.token_mismatch_count += 1,
            "CONFIG_MISMATCH" => id_sum.config_mismatch_count += 1,
            _ => id_sum.rpc_lookup_failed_count += 1,
        }
        if r.status != "VERIFIED" {
            non_verified.push(r.clone());
        }
    }

    // Aggregate Fee-to-Quote Parity Summary.
    let mut p_exact = 0usize;
    let mut p_mismatch = 0usize;
    let mut p_unavail = 0usize;
    let mut p_by_proto: BTreeMap<String, usize> = BTreeMap::new();
    let mut p_exact_by_proto: BTreeMap<String, usize> = BTreeMap::new();
    for r in &parity_records {
        *p_by_proto.entry(r.protocol.clone()).or_default() += 1;
        match r.status.as_str() {
            "PARITY_EXACT_MATCH" => {
                p_exact += 1;
                *p_exact_by_proto.entry(r.protocol.clone()).or_default() += 1;
            }
            "PARITY_MISMATCH" => p_mismatch += 1,
            _ => p_unavail += 1,
        }
    }
    let parity_note = if hist_fee_changed == 0 {
        "Zero live historical fee changes vs snapshot occurred in these 3 windows; dynamic-fee-change mismatch/match regression is verified in unit tests.".to_string()
    } else {
        format!("{hist_fee_changed} live historical fee changes vs snapshot were observed and evaluated through independent local-quoter parity.")
    };

    let report = MultiBlockEvalV4Report {
        chain_id: BASE_CHAIN_ID,
        phase: "0.8.0.2.6.3".to_string(),
        registry_source: registry_path.display().to_string(),
        eligible_tokens_count: token_addrs.len(),
        excluded_unverified_tokens,
        total_registry_pools: eligible_pools.len(),
        total_eligible_routes,
        windows_evaluated: window_summaries,
        pool_identity_summary: id_sum,
        historical_fee_retrieval_summary: HistoricalFeeRetrievalSummary {
            lookups_total: hist_fee_total,
            lookups_ok: hist_fee_ok,
            lookups_unavailable: hist_fee_unavail,
            fee_changed_from_snapshot_count: hist_fee_changed,
            by_protocol: hist_fee_by_proto,
        },
        fee_to_quote_parity_summary: FeeToQuoteParitySummary {
            checks_total: parity_records.len(),
            exact_matches: p_exact,
            mismatches: p_mismatch,
            unavailable: p_unavail,
            dynamic_fee_changes_observed_live: hist_fee_changed,
            by_protocol: p_by_proto,
            exact_matches_by_protocol: p_exact_by_proto,
            note: parity_note,
        },
        provider_agreement_summary: ProviderAgreementSummary {
            primary_rpc_redacted: redact_url(&primary_rpc),
            secondary_rpc_redacted: redact_url(&secondary_rpc),
            preserved_v3_historical_evidence:
                "reports/phase_0_8_0_2_6_2_protocol_stratified_eval_v3.json: 48/48 exact-wei matches across 15/15 protocol combos, 11/11 pairs, 5/5 borrow symbols".to_string(),
            v4_secondary_checks_count: 0,
            v4_exact_matches: 0,
            v4_mismatches: 0,
            v4_failures: 0,
        },
        execution_evidence_summary: ExecutionEvidenceSummary {
            positive_gross_candidates_count: 0,
            cost_complete_candidates_count: 0,
            positive_net_0_gwei_count: 0,
            execution_simulated_candidates_count: 0,
            note: "Phase 0.8.0.2.6.3 focuses on pool identity and fee-to-quote parity; no execution simulations or live trades performed.".to_string(),
        },
        checked_arithmetic_note:
            "Replaced saturating_add in build_representative_signed_envelope_checked and saturating_pow in default_loan_for_symbol_checked with explicit checked arithmetic and overflow errors.".to_string(),
        limitations: vec![
            "Aerodrome fee-to-quote parity covers a bounded representative subset of AerodromeV2 and AerodromeCL pools across 3 separated windows, not all 39 Aerodrome pools.".to_string(),
            "Runtime code hash consistency compares each pool against the dominant factory-verified cohort hash/proxy implementation for its protocol at that blockHash.".to_string(),
            "Does not claim Base arbitrage is unprofitable generally; 30-day collection remains paused pending independent review.".to_string(),
        ],
        pool_identity_non_verified: non_verified,
        aerodrome_fee_parity_records: parity_records,
    };

    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(&output_path, serde_json::to_string_pretty(&report)?)?;
    println!(
        "Phase 0.8.0.2.6.3 complete: identity_verified={}/{} unborn={} inv_bc={} unexp_bc={} fac_mis={} tok_mis={} cfg_mis={} rpc_fail={} eip1167={} eip1967={} | aero_fees_ok={}/{} changed={} | parity_exact={}/{} mismatch={} unavail={}",
        report.pool_identity_summary.verified_count,
        report.pool_identity_summary.total_checks,
        report.pool_identity_summary.not_yet_deployed_count,
        report.pool_identity_summary.invalid_bytecode_count,
        report.pool_identity_summary.unexpected_bytecode_count,
        report.pool_identity_summary.factory_mismatch_count,
        report.pool_identity_summary.token_mismatch_count,
        report.pool_identity_summary.config_mismatch_count,
        report.pool_identity_summary.rpc_lookup_failed_count,
        report.pool_identity_summary.eip1167_minimal_proxy_pools_detected,
        report.pool_identity_summary.eip1967_proxy_pools_detected,
        report.historical_fee_retrieval_summary.lookups_ok,
        report.historical_fee_retrieval_summary.lookups_total,
        report.historical_fee_retrieval_summary.fee_changed_from_snapshot_count,
        report.fee_to_quote_parity_summary.exact_matches,
        report.fee_to_quote_parity_summary.checks_total,
        report.fee_to_quote_parity_summary.mismatches,
        report.fee_to_quote_parity_summary.unavailable,
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::pool_state::{ProtocolPoolState, TickMapCompleteness};

    #[test]
    fn test_pool_identity_classifier_rejects_code_only_and_each_mismatch() {
        assert_eq!(
            classify_pool_identity_status(None, true, true, true, true, true),
            "VERIFIED"
        );
        assert_eq!(
            classify_pool_identity_status(Some("NOT_YET_DEPLOYED"), true, true, true, true, true),
            "NOT_YET_DEPLOYED"
        );
        assert_eq!(
            classify_pool_identity_status(Some("RPC_LOOKUP_FAILED"), true, true, true, true, true),
            "RPC_LOOKUP_FAILED"
        );
        assert_eq!(
            classify_pool_identity_status(None, false, true, true, true, true),
            "FACTORY_MISMATCH"
        );
        assert_eq!(
            classify_pool_identity_status(None, true, false, true, true, true),
            "FACTORY_MISMATCH"
        );
        assert_eq!(
            classify_pool_identity_status(None, true, true, false, true, true),
            "TOKEN_MISMATCH"
        );
        assert_eq!(
            classify_pool_identity_status(None, true, true, true, false, true),
            "CONFIG_MISMATCH"
        );
        assert_eq!(
            classify_pool_identity_status(None, true, true, true, true, false),
            "UNEXPECTED_BYTECODE"
        );
    }

    #[test]
    fn test_eip1167_minimal_proxy_detection_and_bytecode_decode() {
        let mut bc = Vec::new();
        bc.extend_from_slice(&[0x36, 0x3d, 0x3d, 0x37, 0x3d, 0x3d, 0x3d, 0x36, 0x3d, 0x73]);
        let impl_addr = Address::from_str("0x1111111111111111111111111111111111111111").unwrap();
        bc.extend_from_slice(impl_addr.as_slice());
        bc.extend_from_slice(&[
            0x5a, 0xf4, 0x3d, 0x82, 0x80, 0x3e, 0x90, 0x3d, 0x91, 0x60, 0x2b, 0x57, 0xfd, 0x5b,
            0xf3,
        ]);
        assert_eq!(detect_eip1167_proxy_impl(&bc), Some(impl_addr));
        assert_eq!(detect_eip1167_proxy_impl(&[0x60, 0x80, 0x60, 0x40]), None);
        assert_eq!(
            decode_runtime_bytecode(Ok("0x")).unwrap_err().0,
            "NOT_YET_DEPLOYED"
        );
        assert_eq!(
            decode_runtime_bytecode(Ok("0x123")).unwrap_err().0,
            "INVALID_BYTECODE"
        );
        assert_eq!(
            decode_runtime_bytecode(Err("timeout")).unwrap_err().0,
            "RPC_LOOKUP_FAILED"
        );
    }

    #[test]
    fn test_aerodrome_dynamic_fee_change_regression_cl_and_v2() {
        let t0 = Address::from_str("0x4200000000000000000000000000000000000006").unwrap();
        let t1 = Address::from_str("0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913").unwrap();

        // AerodromeCL dynamic fee shift (115 pips snapshot -> 146 pips historical).
        let cl_state = ProtocolPoolState::AerodromeCL {
            sqrt_price_x96: U256::from(1u128 << 96),
            tick: 0,
            liquidity: 1_000_000_000_000_000_000_000u128,
            tick_spacing: 100,
            tick_completeness: TickMapCompleteness::Complete {
                word_min: -10,
                word_max: 10,
                initialized_ticks: 0,
            },
            ticks: std::collections::BTreeMap::new(),
        };
        let q_snap = quote_pool_local(
            &cl_state,
            &LocalPoolParams {
                token0: t0,
                token1: t1,
                decimals0: 18,
                decimals1: 6,
                fee_bps_or_pips: 115,
            },
            true,
            1_000_000_000_000_000,
        )
        .unwrap();
        let q_hist = quote_pool_local(
            &cl_state,
            &LocalPoolParams {
                token0: t0,
                token1: t1,
                decimals0: 18,
                decimals1: 6,
                fee_bps_or_pips: 146,
            },
            true,
            1_000_000_000_000_000,
        )
        .unwrap();
        assert!(q_hist.amount_out < q_snap.amount_out);

        // AerodromeV2 dynamic fee shift (30 bps snapshot -> 5 bps historical).
        let v2_state = ProtocolPoolState::AerodromeV2 {
            reserve0: 1_000_000_000_000_000_000_000,
            reserve1: 1_000_000_000_000_000_000_000,
            block_timestamp_last: 0,
            stable: false,
        };
        let v2_snap = quote_pool_local(
            &v2_state,
            &LocalPoolParams {
                token0: t0,
                token1: t1,
                decimals0: 18,
                decimals1: 18,
                fee_bps_or_pips: 30,
            },
            true,
            1_000_000_000_000_000_000,
        )
        .unwrap();
        let v2_hist = quote_pool_local(
            &v2_state,
            &LocalPoolParams {
                token0: t0,
                token1: t1,
                decimals0: 18,
                decimals1: 18,
                fee_bps_or_pips: 5,
            },
            true,
            1_000_000_000_000_000_000,
        )
        .unwrap();
        assert!(v2_hist.amount_out > v2_snap.amount_out);
    }

    #[test]
    fn test_checked_envelope_and_loan_scale_reject_overflow() {
        let dummy = Address::from_str("0x4200000000000000000000000000000000000006").unwrap();
        let leg = SwapLegSpec {
            kind: DexKind::UniswapV2,
            router: dummy,
            factory: dummy,
            fee_or_tick_spacing: 3000,
            stable: false,
        };
        assert!(build_representative_signed_envelope_checked(
            dummy,
            dummy,
            100,
            leg.clone(),
            leg,
            u128::MAX,
            396_040
        )
        .is_err());
        assert!(default_loan_for_symbol_checked("UNKNOWN", 40).is_err());
    }
}
