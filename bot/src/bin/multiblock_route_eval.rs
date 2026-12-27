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
const ANVIL_THROW_AWAY_KEY: &str =
    "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
const ANVIL_DUMMY_EXEC_ADDR: &str = "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266";

sol! {
    #[sol(rpc)]
    interface IBalancerVaultMb {
        function getProtocolFeesCollector() external view returns (address);
    }

    #[sol(rpc)]
    interface IProtocolFeesCollectorMb {
        function getFlashLoanFeePercentage() external view returns (uint256);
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
    stable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EvalRoute {
    borrow_symbol: String,
    inter_symbol: String,
    pair_label: String,
    leg1_pool: String,
    leg1_protocol: String,
    leg2_pool: String,
    leg2_protocol: String,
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
struct MultiBlockEvalReport {
    chain_id: u64,
    registry_source: String,
    primary_rpc_redacted: String,
    secondary_rpc_redacted: String,
    eligible_tokens_count: usize,
    excluded_unverified_tokens: Vec<String>,
    eligible_pools_count: usize,
    total_eligible_routes: usize,
    routes_sampled_per_block: usize,
    windows_evaluated: Vec<WindowBlockRecord>,
    total_attempted_quote_pairs: usize,
    total_successful_quote_pairs: usize,
    total_failed_quote_pairs: usize,
    total_zero_output_skipped: usize,
    total_unavailable_state_skipped: usize,
    positive_gross_candidates_count: usize,
    cost_complete_candidates_count: usize,
    positive_net_0_gwei_count: usize,
    execution_simulated_candidates_count: usize,
    independent_provider_checks_count: usize,
    independent_exact_matches: usize,
    independent_mismatches: usize,
    independent_failures: usize,
    l1_fee_method_label: String,
    qualifications_preserved: Vec<String>,
    limitations: Vec<String>,
    candidates: Vec<CandidateRecord>,
    independent_checks: Vec<IndependentProviderCheck>,
}

fn is_token_strictly_eligible(t: &RegistryToken) -> bool {
    t.symbol_lookup_status == "OK"
        && t.symbol_matches_expected == Some(true)
        && t.balancer_balance_status == "OK"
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
    let mut output = PathBuf::from("reports/phase_0_8_0_2_6_multiblock_route_eval.json");
    let mut routes_per_block = 22usize;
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
    let vault = IBalancerVaultMb::new(Address::from_str(BALANCER_V2_VAULT)?, &primary_provider);
    let max_retries = 5usize;

    // 1. Strict fail-closed token eligibility gate (symbol OK + matches + Balancer balance OK).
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

    // 2. Build eligible pools & round-robin stratified routes across all 11 pairs.
    let mut legs_by_pool: HashMap<String, VerifiedSwapLeg> = HashMap::new();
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

    // 3. Evaluate across 3 separated historical windows (early, middle, late relative to registry block).
    let base_blk = reg.snapshot_block;
    let windows: Vec<(&str, u64)> = vec![
        ("early_window_minus_2000", base_blk.saturating_sub(2000)),
        ("middle_window_minus_1000", base_blk.saturating_sub(1000)),
        ("late_window_snapshot", base_blk),
    ];

    let mut window_records = Vec::new();
    let mut candidates = Vec::new();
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
        let bid = BlockId::Hash(bhash.into());
        let base_fee_opt = blk.header.base_fee_per_gas.map(|v| v as u128);

        // Fresh per-block Balancer flash-loan fee lookup (never hardcoded globally!).
        let (bal_fee_opt, bal_status, bal_err) = match retry_rpc(max_retries, "bal_col", || async {
            Ok(vault.getProtocolFeesCollector().block(bid).call().await?._0)
        })
        .await
        {
            Ok(col) => {
                let c = IProtocolFeesCollectorMb::new(col, &primary_provider);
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

        let mut w_att = 0usize;
        let mut w_ok = 0usize;
        let mut w_fail = 0usize;
        let mut w_zero = 0usize;
        let mut w_unavail = 0usize;
        let mut w_pg = 0usize;
        let mut w_cc = 0usize;
        let mut w_pn = 0usize;
        let mut verified_for_window = 0usize;

        for &r in &sampled_routes {
            let (Some(leg1), Some(leg2)) = (
                legs_by_pool.get(&r.leg1_pool),
                legs_by_pool.get(&r.leg2_pool),
            ) else {
                w_unavail += 1;
                total_unavail += 1;
                continue;
            };
            let b_addr = token_addrs[&r.borrow_symbol];
            let i_addr = token_addrs[&r.inter_symbol];
            let loan = default_loan_for_symbol(&r.borrow_symbol, token_decs[&r.borrow_symbol]);
            w_att += 1;
            total_attempted += 1;
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            let q1 = match retry_rpc(3, "mb_leg1", || async {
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
            let q2 = match retry_rpc(3, "mb_leg2", || async {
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
            if is_pg || verified_for_window < 2 {
                verify_queue.push((wlabel.to_string(), bnum, bhash, r, loan, q1, q2));
                if !is_pg {
                    verified_for_window += 1;
                }
            }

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
                        Ok(raw_env) => retry_rpc(3, "mb_oracle_l1", || async {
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
                let (cost_complete, net_pos_opt, pre_str, post_str) = if r.borrow_symbol == "WETH" {
                    if let (Some(bf_pct), Some(l2), Some(l1)) = (bal_fee_opt, l2_opt, l1_opt) {
                        let scale = U256::from(1_000_000_000_000_000_000u128);
                        let ff = u128::try_from(
                            U256::from(loan)
                                .saturating_mul(bf_pct)
                                .saturating_add(scale - U256::from(1u8))
                                / scale,
                        )
                        .unwrap_or(0);
                        let pre = (gross as i128)
                            .saturating_sub(ff as i128)
                            .saturating_sub(l2 as i128)
                            .saturating_sub(l1 as i128);
                        let post = if pre > 0 {
                            compute_post_tax_net_wei(pre as u128)
                                .ok()
                                .map(|(_, n)| n as i128)
                                .unwrap_or(pre)
                        } else {
                            pre
                        };
                        w_cc += 1;
                        total_cost_complete += 1;
                        if pre > 0 {
                            w_pn += 1;
                            total_pos_net += 1;
                        }
                        (
                            true,
                            Some(pre > 0),
                            Some(pre.to_string()),
                            Some(post.to_string()),
                        )
                    } else {
                        (false, None, None, None)
                    }
                } else {
                    (false, None, None, None)
                };
                candidates.push(CandidateRecord {
                    window_label: wlabel.to_string(),
                    block_number: bnum,
                    block_hash: format!("{bhash:?}"),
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
                    cost_complete,
                    net_positive_at_0_gwei: net_pos_opt,
                    pre_tax_net_0_gwei_raw: pre_str,
                    post_tax_net_0_gwei_raw: post_str,
                    execution_simulated: false,
                });
            }
        }

        window_records.push(WindowBlockRecord {
            window_label: wlabel.to_string(),
            block_number: bnum,
            block_hash: format!("{bhash:?}"),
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

    // 4. Stratified quote cross-verification against second independent Base RPC provider.
    let mut ind_checks = Vec::new();
    let mut ind_exact = 0usize;
    let mut ind_mismatch = 0usize;
    let mut ind_fail = 0usize;

    for (wlabel, bnum, bhash, r, loan, p1, p2) in verify_queue {
        let leg1 = &legs_by_pool[&r.leg1_pool];
        let leg2 = &legs_by_pool[&r.leg2_pool];
        let b_addr = token_addrs[&r.borrow_symbol];
        let i_addr = token_addrs[&r.inter_symbol];
        let bid = BlockId::Hash(bhash.into());
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let sq1 = retry_rpc(3, "sec_leg1", || async {
            quote_leg_at_block(&secondary_provider, leg1, b_addr, i_addr, loan, bid).await
        })
        .await;
        match sq1 {
            Ok(o1) => {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                let sq2 = retry_rpc(3, "sec_leg2", || async {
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

    let report = MultiBlockEvalReport {
        chain_id: BASE_CHAIN_ID,
        registry_source: registry_path.display().to_string(),
        primary_rpc_redacted: redact_url(&primary_rpc),
        secondary_rpc_redacted: redact_url(&secondary_rpc),
        eligible_tokens_count: token_addrs.len(),
        excluded_unverified_tokens,
        eligible_pools_count: eligible_pools.len(),
        total_eligible_routes: all_routes.len(),
        routes_sampled_per_block: sampled_routes.len(),
        windows_evaluated: window_records,
        total_attempted_quote_pairs: total_attempted,
        total_successful_quote_pairs: total_ok,
        total_failed_quote_pairs: total_fail,
        total_zero_output_skipped: total_zero,
        total_unavailable_state_skipped: total_unavail,
        positive_gross_candidates_count: total_pos_gross,
        cost_complete_candidates_count: total_cost_complete,
        positive_net_0_gwei_count: total_pos_net,
        execution_simulated_candidates_count: 0,
        independent_provider_checks_count: ind_checks.len(),
        independent_exact_matches: ind_exact,
        independent_mismatches: ind_mismatch,
        independent_failures: ind_fail,
        l1_fee_method_label: "REPRESENTATIVE_SIGNED_EIP1559_ENVELOPE".to_string(),
        qualifications_preserved: vec![
            "Signed EIP-1559 envelope is REPRESENTATIVE (throwaway key, dummy recipient, nonce=1), not the exact production signed transaction.".to_string(),
            "L2 fee uses 0 gwei priority fee (base fee floor only) and route-family gas references where measured; UniV2/AeroCL/non-WETH-USDC use provisional 396,040 reference.".to_string(),
            "Tokens failing on-chain symbol match or Balancer balance lookup are strictly excluded from route eligibility.".to_string(),
            "Balancer flash-loan fee is queried freshly at every evaluation block; never hardcoded globally.".to_string(),
        ],
        limitations: vec![
            "Evaluates 3 separated single-block windows across a stratified route sample (22 routes/block across all 11 pairs) rather than full 1,152-route contiguous 30-day replay.".to_string(),
            "Does not claim Base arbitrage is unprofitable generally.".to_string(),
        ],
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
        "Phase 0.8.0.2.6 complete: windows={} attempted={} ok={} fail={} | pos_gross={} cost_complete={} pos_net_0g={} | ind_checks={} exact={} mismatch={} fail={}",
        report.windows_evaluated.len(),
        report.total_attempted_quote_pairs,
        report.total_successful_quote_pairs,
        report.total_failed_quote_pairs,
        report.positive_gross_candidates_count,
        report.cost_complete_candidates_count,
        report.positive_net_0_gwei_count,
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
    fn test_strict_token_eligibility_excludes_failed_or_mismatched_symbol() {
        let ok = RegistryToken {
            expected_symbol: "WETH".to_string(),
            symbol_lookup_status: "OK".to_string(),
            symbol_matches_expected: Some(true),
            address: "0x4200000000000000000000000000000000000006".to_string(),
            decimals: 18,
            balancer_balance_status: "OK".to_string(),
            borrowable_from_balancer: true,
        };
        let bad_sym = RegistryToken {
            symbol_lookup_status: "FAILED".to_string(),
            ..ok.clone()
        };
        let mismatch = RegistryToken {
            symbol_matches_expected: Some(false),
            ..ok.clone()
        };
        assert!(is_token_strictly_eligible(&ok));
        assert!(!is_token_strictly_eligible(&bad_sym));
        assert!(!is_token_strictly_eligible(&mismatch));
    }

    #[test]
    fn test_route_family_gas_references() {
        assert_eq!(
            route_family_gas("UniswapV3", "UniswapV3", "USDC/WETH").0,
            338_338
        );
        assert_eq!(
            route_family_gas("AerodromeV2", "UniswapV3", "USDC/WETH").0,
            396_040
        );
        assert_eq!(
            route_family_gas("UniswapV3", "AerodromeV2", "USDC/WETH").0,
            434_612
        );
        assert_eq!(
            route_family_gas("UniswapV2", "AerodromeCL", "WETH/cbBTC").1,
            "PROVISIONAL_396040_REFERENCE"
        );
    }
}
