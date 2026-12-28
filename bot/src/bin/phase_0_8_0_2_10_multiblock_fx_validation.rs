use alloy::eips::BlockId;
use alloy::primitives::{Address, B256, U256};
use alloy::providers::{Provider, ProviderBuilder};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use shared::fx_evidence::{
    convert_eth_wei_to_token_raw_checked, derive_block_fx_rate, identity_block_fx_rate,
    AssetIdentity, BlockFxRate, CostProvenance, FxPoolQuote, FxQuoteProvenance,
    MAX_FX_INTRA_POOL_IMPACT_BPS,
};
use shared::opportunity_verifier::{quote_leg_at_block, VerifiedSwapLeg};
use shared::pool_state::PoolProtocol;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::str::FromStr;

const BASE_CHAIN_ID: u64 = 8453;
const DEFAULT_RPC_URL: &str = "https://base-mainnet.public.blastapi.io";
const SMALL_PROBE_WETH_WEI: u128 = 10_000_000_000_000_000; // 0.01 WETH
const LARGE_PROBE_WETH_WEI: u128 = 50_000_000_000_000_000; // 0.05 WETH
const EXAMPLE_L2_GAS: u64 = 421_546; // Phase 0.8.0.2.8.1 UniV2->AeroCL successful backrun
const EXAMPLE_L1_FEE_WEI: u128 = 1_207_094_229;
const STABILITY_DRIFT_LIMIT_BPS: u64 = 500;
const STABILITY_CONSERVATIVE_SPREAD_LIMIT_BPS: u64 = 500;

/// Default 5 historical Base Mainnet blocks spanning 4,000 blocks (~13.3m at actual 0.2s/block).
/// Blocks 75917691, 75918691, and 75919691 are independently pinned to prior phase hashes.
const DEFAULT_BLOCKS: [u64; 5] = [75915691, 75916691, 75917691, 75918691, 75919691];

fn pinned_hash_for_block(block_number: u64) -> Option<&'static str> {
    match block_number {
        75917691 => Some("0x5bfb20275dd3b4d7be4db9c58aeb17504cc4989a2583c3c79bd55e694ad4382d"),
        75918691 => Some("0x39c1c77afe9febc40d10264027b4d0a6c0b15b384bc605767ce1c5a0cda0093c"),
        75919691 => Some("0x4ce0908385c4fe5fcfc0431457a6da22b93a7ee1a716d02c83e635efc3b40eb3"),
        _ => None,
    }
}

#[derive(Debug, Deserialize)]
struct RegistryReport {
    chain_id: Option<u64>,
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
    borrowable_from_balancer: bool,
}

#[derive(Debug, Deserialize, Clone)]
struct RegistryPool {
    pool: String,
    protocol: String,
    token0_symbol: String,
    token1_symbol: String,
    factory: String,
    router_or_quoter: String,
    fee_or_tick_spacing: i32,
    stable: bool,
}

#[derive(Debug, Serialize, Clone)]
struct PoolDiagnostic {
    pool: String,
    protocol: String,
    fee_or_tick_spacing: i32,
    small_out_raw: Option<String>,
    large_out_raw: Option<String>,
    intra_pool_impact_bps: Option<u64>,
    accepted: bool,
    rejection_reason: Option<String>,
}

#[derive(Debug, Serialize, Clone)]
struct AssetBlockFxResult {
    asset: AssetIdentity,
    status: String,
    error: Option<String>,
    weth_identity_verified: bool,
    block_fx_rate: Option<BlockFxRate>,
    example_cost_conversion_estimated: Option<serde_json::Value>,
    offline_replay_verified: bool,
    quote_attempts: usize,
    quote_successes: usize,
    quote_failures: usize,
    pool_diagnostics: Vec<PoolDiagnostic>,
    accepted_quotes_evidence: Vec<FxPoolQuote>,
}

#[derive(Debug, Serialize, Clone)]
struct BlockFxSnapshotReport {
    block_number: u64,
    block_hash: String,
    parent_hash: String,
    timestamp: Option<u64>,
    pinned_hash_matched: Option<bool>,
    rpc_chain_id_verified: u64,
    base_fee_per_gas_wei: Option<u128>,
    assets_evaluated: usize,
    assets_verified: usize,
    assets_failed_closed: usize,
    results: Vec<AssetBlockFxResult>,
}

#[derive(Debug, Serialize)]
struct AssetStabilitySummary {
    symbol: String,
    address: String,
    decimals: u8,
    total_blocks: usize,
    blocks_verified: usize,
    blocks_failed_closed: usize,
    evidence_classification: String,
    median_rate_min: Option<String>,
    median_rate_max: Option<String>,
    median_cross_block_drift_bps: Option<u64>,
    conservative_max_rate_min: Option<String>,
    conservative_max_rate_max: Option<String>,
    max_conservative_over_median_spread_bps: Option<u64>,
    max_intra_pool_impact_bps_across_blocks: Option<u64>,
    max_cross_pool_dispersion_bps_across_blocks: Option<u64>,
    pool_acceptance_counts: BTreeMap<String, String>,
    offline_replay_matches: usize,
    offline_replay_expected: usize,
}

#[derive(Debug, Serialize)]
struct MultiBlockFxValidationReport {
    chain_id: u64,
    registry_chain_id_verified: u64,
    phase: String,
    title: String,
    rpc_url_redacted: String,
    blocks_requested: Vec<u64>,
    blocks_completed: usize,
    stability_policy: String,
    price_source_independence_note: String,
    cost_provenance_disclosure: String,
    no_interpolation_guarantee: String,
    all_offline_replays_full_struct_verified: bool,
    asset_summaries: Vec<AssetStabilitySummary>,
    snapshots: Vec<BlockFxSnapshotReport>,
    safety_state: SafetyState,
}

#[derive(Debug, Serialize)]
struct SafetyState {
    dry_run: bool,
    research_mode: bool,
    deployed_capital_inr: u64,
    live_broadcasting: bool,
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

fn redact_url(url: &str) -> String {
    if let Some((scheme, rest)) = url.split_once("://") {
        format!("{scheme}://{}", rest.split('/').next().unwrap_or(""))
    } else {
        url.to_string()
    }
}

fn bps_diff_u256(high: U256, low: U256, denom: U256) -> Option<u64> {
    if denom.is_zero() || high < low {
        return None;
    }
    let diff = high.checked_sub(low)?;
    let num = diff.checked_mul(U256::from(10_000u64))?;
    u64::try_from(num / denom).ok()
}

fn classify_asset_stability(
    total_blocks: usize,
    blocks_verified: usize,
    median_drift_bps: Option<u64>,
    max_cons_spread_bps: Option<u64>,
) -> &'static str {
    if blocks_verified == 0 {
        return "UNAVAILABLE_FAILED_CLOSED";
    }
    if blocks_verified < total_blocks {
        return "PARTIAL_UNRELIABLE";
    }
    let drift_ok = median_drift_bps.is_some_and(|d| d <= STABILITY_DRIFT_LIMIT_BPS);
    let spread_ok =
        max_cons_spread_bps.is_some_and(|s| s <= STABILITY_CONSERVATIVE_SPREAD_LIMIT_BPS);
    if drift_ok && spread_ok {
        "STABLE_VERIFIED"
    } else {
        "VOLATILE_OR_DISPERSED"
    }
}

/// Re-derives the complete `BlockFxRate` from recorded `FxPoolQuote` evidence and requires
/// exact full-struct equality (`PartialEq` across every field: chain/block/hash, asset
/// identities, direction, median, conservative max, source pools, sorted pool rates,
/// intra-pool max impact, cross-pool dispersion, and method).
#[allow(clippy::too_many_arguments)]
fn verify_offline_replay(
    chain_id: u64,
    block_number: u64,
    block_hash: B256,
    weth: &AssetIdentity,
    asset: &AssetIdentity,
    recorded_quotes: &[FxPoolQuote],
    recorded_fx: &BlockFxRate,
) -> Result<bool> {
    let replayed = if asset.address == weth.address {
        identity_block_fx_rate(chain_id, block_number, block_hash, asset.clone())?
    } else {
        derive_block_fx_rate(
            chain_id,
            block_number,
            block_hash,
            weth,
            asset,
            recorded_quotes,
        )?
    };
    Ok(replayed == *recorded_fx)
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let mut rpc_url = DEFAULT_RPC_URL.to_string();
    let mut registry =
        PathBuf::from("reports/phase_0_8_0_2_5_1_expanded_market_universe_corrected.json");
    let mut output = PathBuf::from("reports/phase_0_8_0_2_10_multiblock_fx_validation.json");
    let mut blocks: Vec<u64> = DEFAULT_BLOCKS.to_vec();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--rpc-url" => {
                i += 1;
                rpc_url = args.get(i).context("--rpc-url")?.clone();
            }
            "--registry" => {
                i += 1;
                registry = PathBuf::from(args.get(i).context("--registry")?);
            }
            "--output" => {
                i += 1;
                output = PathBuf::from(args.get(i).context("--output")?);
            }
            "--blocks" => {
                i += 1;
                let raw = args.get(i).context("--blocks")?;
                blocks = raw
                    .split(',')
                    .map(|s| s.trim().parse::<u64>())
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .context("invalid --blocks list")?;
                if blocks.is_empty() {
                    bail!("--blocks list cannot be empty");
                }
            }
            other => bail!("Unknown arg: {other}"),
        }
        i += 1;
    }

    let reg: RegistryReport = serde_json::from_str(&std::fs::read_to_string(&registry)?)?;
    let reg_chain_id = reg
        .chain_id
        .context("Registry JSON missing required chain_id field")?;
    if reg_chain_id != BASE_CHAIN_ID {
        bail!("Registry chain_id mismatch: got {reg_chain_id}, expected {BASE_CHAIN_ID}");
    }

    let provider = ProviderBuilder::new().on_http(rpc_url.parse()?);
    let mut borrowable: Vec<AssetIdentity> = Vec::new();
    let mut token_map: HashMap<String, AssetIdentity> = HashMap::new();
    for t in &reg.tokens {
        if t.symbol_lookup_status == "OK" && t.symbol_matches_expected == Some(true) {
            let id = AssetIdentity {
                chain_id: BASE_CHAIN_ID,
                symbol: t.expected_symbol.clone(),
                address: Address::from_str(&t.address)?,
                decimals: t.decimals,
            };
            token_map.insert(t.expected_symbol.clone(), id.clone());
            if t.borrowable_from_balancer {
                borrowable.push(id);
            }
        }
    }
    let weth = token_map
        .get("WETH")
        .context("WETH missing from registry")?
        .clone();

    let mut snapshots: Vec<BlockFxSnapshotReport> = Vec::new();
    let mut all_replays_ok = true;

    for &bnum in &blocks {
        // Re-verify live RPC eth_chainId at EVERY block.
        let rpc_chain_id = provider.get_chain_id().await?;
        if rpc_chain_id != BASE_CHAIN_ID {
            bail!(
                "RPC eth_chainId mismatch at block {bnum}: got {rpc_chain_id}, expected {BASE_CHAIN_ID}"
            );
        }

        let blk: serde_json::Value = provider
            .raw_request(
                "eth_getBlockByNumber".into(),
                serde_json::json!([format!("0x{bnum:x}"), false]),
            )
            .await?;
        let bhash_str = blk["hash"]
            .as_str()
            .context("missing block hash")?
            .to_string();
        let parent_hash = blk["parentHash"]
            .as_str()
            .context("missing parentHash")?
            .to_string();
        let timestamp = blk["timestamp"]
            .as_str()
            .and_then(|s| s.strip_prefix("0x"))
            .and_then(|h| u64::from_str_radix(h, 16).ok());
        let pinned_hash_matched = if let Some(expected_hex) = pinned_hash_for_block(bnum) {
            let matched = bhash_str.eq_ignore_ascii_case(expected_hex);
            if !matched {
                bail!("Pinned block hash mismatch at {bnum}: got {bhash_str}, expected {expected_hex}");
            }
            Some(true)
        } else {
            None
        };
        let bhash = B256::from_str(&bhash_str)?;
        let bid = BlockId::Hash(bhash.into());
        let base_fee_opt = blk["baseFeePerGas"]
            .as_str()
            .and_then(|s| s.strip_prefix("0x"))
            .and_then(|h| u128::from_str_radix(h, 16).ok());
        let example_total_eth_cost_wei = base_fee_opt
            .and_then(|bf| bf.checked_mul(EXAMPLE_L2_GAS as u128))
            .and_then(|l2| l2.checked_add(EXAMPLE_L1_FEE_WEI));

        let mut results = Vec::new();
        let mut verified_n = 0usize;
        let mut failed_n = 0usize;

        for asset in &borrowable {
            if asset.address == weth.address {
                let fx = identity_block_fx_rate(BASE_CHAIN_ID, bnum, bhash, asset.clone())?;
                let ex = example_total_eth_cost_wei.and_then(|wei| {
                    convert_eth_wei_to_token_raw_checked(
                        wei,
                        Some(&fx),
                        BASE_CHAIN_ID,
                        bnum,
                        bhash,
                        &weth,
                        asset,
                        CostProvenance::HypotheticalScenario,
                    )
                    .ok()
                    .and_then(|c| serde_json::to_value(c).ok())
                });
                let replay_ok =
                    verify_offline_replay(BASE_CHAIN_ID, bnum, bhash, &weth, asset, &[], &fx)?;
                if !replay_ok {
                    all_replays_ok = false;
                }
                verified_n += 1;
                results.push(AssetBlockFxResult {
                    asset: asset.clone(),
                    status: "VERIFIED".to_string(),
                    error: None,
                    weth_identity_verified: true,
                    block_fx_rate: Some(fx),
                    example_cost_conversion_estimated: ex,
                    offline_replay_verified: replay_ok,
                    quote_attempts: 0,
                    quote_successes: 0,
                    quote_failures: 0,
                    pool_diagnostics: Vec::new(),
                    accepted_quotes_evidence: Vec::new(),
                });
                continue;
            }

            let mut candidates: Vec<&RegistryPool> = reg
                .validated_pools
                .iter()
                .filter(|p| {
                    (p.token0_symbol == "WETH" && p.token1_symbol == asset.symbol)
                        || (p.token1_symbol == "WETH" && p.token0_symbol == asset.symbol)
                })
                .collect();
            candidates.sort_by_key(|p| match p.protocol.as_str() {
                "UniswapV3" => (0, p.fee_or_tick_spacing),
                "AerodromeCL" => (1, p.fee_or_tick_spacing),
                "AerodromeV2" => (2, p.fee_or_tick_spacing),
                _ => (3, p.fee_or_tick_spacing),
            });
            let picked: Vec<&RegistryPool> = candidates.into_iter().take(4).collect();

            let mut quotes: Vec<FxPoolQuote> = Vec::new();
            let mut pool_diagnostics: Vec<PoolDiagnostic> = Vec::new();
            let mut q_att = 0usize;
            let mut q_ok = 0usize;
            let mut q_fail = 0usize;

            for p in picked {
                let Ok(proto) = parse_protocol(&p.protocol) else {
                    continue;
                };
                let leg = VerifiedSwapLeg {
                    pool: Address::from_str(&p.pool)?,
                    protocol: proto,
                    router_or_quoter: Address::from_str(&p.router_or_quoter)?,
                    factory: Address::from_str(&p.factory)?,
                    fee_or_tick_spacing: p.fee_or_tick_spacing,
                    stable: p.stable,
                };
                let mut small_out: Option<u128> = None;
                let mut large_out: Option<u128> = None;
                let mut pool_quotes: Vec<FxPoolQuote> = Vec::new();
                for (idx, amt) in [SMALL_PROBE_WETH_WEI, LARGE_PROBE_WETH_WEI]
                    .into_iter()
                    .enumerate()
                {
                    q_att += 1;
                    match quote_leg_at_block(&provider, &leg, weth.address, asset.address, amt, bid)
                        .await
                    {
                        Ok(out) if out > 0 => {
                            q_ok += 1;
                            if idx == 0 {
                                small_out = Some(out);
                            } else {
                                large_out = Some(out);
                            }
                            pool_quotes.push(FxPoolQuote {
                                chain_id: BASE_CHAIN_ID,
                                block_number: bnum,
                                block_hash: bhash,
                                pool: leg.pool,
                                protocol: p.protocol.clone(),
                                base_asset: weth.clone(),
                                quote_asset: asset.clone(),
                                amount_in_base_wei: amt,
                                amount_out_quote_raw: out,
                                provenance: FxQuoteProvenance::ExactBlockRpcQuoter,
                            });
                        }
                        _ => q_fail += 1,
                    }
                }

                if let (Some(so), Some(lo)) = (small_out, large_out) {
                    let expected_5x = so.saturating_mul(5);
                    let impact_bps = if expected_5x > 0 {
                        Some((expected_5x.abs_diff(lo).saturating_mul(10_000) / expected_5x) as u64)
                    } else {
                        None
                    };
                    if let Some(imp) = impact_bps {
                        if imp <= MAX_FX_INTRA_POOL_IMPACT_BPS {
                            quotes.extend(pool_quotes);
                            pool_diagnostics.push(PoolDiagnostic {
                                pool: p.pool.clone(),
                                protocol: p.protocol.clone(),
                                fee_or_tick_spacing: p.fee_or_tick_spacing,
                                small_out_raw: Some(so.to_string()),
                                large_out_raw: Some(lo.to_string()),
                                intra_pool_impact_bps: Some(imp),
                                accepted: true,
                                rejection_reason: None,
                            });
                        } else {
                            pool_diagnostics.push(PoolDiagnostic {
                                pool: p.pool.clone(),
                                protocol: p.protocol.clone(),
                                fee_or_tick_spacing: p.fee_or_tick_spacing,
                                small_out_raw: Some(so.to_string()),
                                large_out_raw: Some(lo.to_string()),
                                intra_pool_impact_bps: Some(imp),
                                accepted: false,
                                rejection_reason: Some(format!(
                                    "INTRA_POOL_IMPACT_EXCEEDED ({imp} bps > {MAX_FX_INTRA_POOL_IMPACT_BPS} bps)"
                                )),
                            });
                        }
                    }
                } else {
                    pool_diagnostics.push(PoolDiagnostic {
                        pool: p.pool.clone(),
                        protocol: p.protocol.clone(),
                        fee_or_tick_spacing: p.fee_or_tick_spacing,
                        small_out_raw: small_out.map(|v| v.to_string()),
                        large_out_raw: large_out.map(|v| v.to_string()),
                        intra_pool_impact_bps: None,
                        accepted: false,
                        rejection_reason: Some("QUOTE_RPC_FAILED_OR_ZERO_OUTPUT".to_string()),
                    });
                }
            }

            match derive_block_fx_rate(BASE_CHAIN_ID, bnum, bhash, &weth, asset, &quotes) {
                Ok(fx) => {
                    let ex = example_total_eth_cost_wei.and_then(|wei| {
                        convert_eth_wei_to_token_raw_checked(
                            wei,
                            Some(&fx),
                            BASE_CHAIN_ID,
                            bnum,
                            bhash,
                            &weth,
                            asset,
                            CostProvenance::HypotheticalScenario,
                        )
                        .ok()
                        .and_then(|c| serde_json::to_value(c).ok())
                    });
                    let replay_ok = verify_offline_replay(
                        BASE_CHAIN_ID,
                        bnum,
                        bhash,
                        &weth,
                        asset,
                        &quotes,
                        &fx,
                    )?;
                    if !replay_ok {
                        all_replays_ok = false;
                    }
                    verified_n += 1;
                    results.push(AssetBlockFxResult {
                        asset: asset.clone(),
                        status: "VERIFIED".to_string(),
                        error: None,
                        weth_identity_verified: fx.base_asset == weth,
                        block_fx_rate: Some(fx),
                        example_cost_conversion_estimated: ex,
                        offline_replay_verified: replay_ok,
                        quote_attempts: q_att,
                        quote_successes: q_ok,
                        quote_failures: q_fail,
                        pool_diagnostics,
                        accepted_quotes_evidence: quotes,
                    });
                }
                Err(e) => {
                    failed_n += 1;
                    results.push(AssetBlockFxResult {
                        asset: asset.clone(),
                        status: "FAILED_CLOSED".to_string(),
                        error: Some(e.to_string()),
                        weth_identity_verified: false,
                        block_fx_rate: None,
                        example_cost_conversion_estimated: None,
                        offline_replay_verified: false,
                        quote_attempts: q_att,
                        quote_successes: q_ok,
                        quote_failures: q_fail,
                        pool_diagnostics,
                        accepted_quotes_evidence: Vec::new(),
                    });
                }
            }
        }

        println!(
            "Block {bnum} ({}): chain_id={rpc_chain_id} pinned={pinned_hash_matched:?} verified={verified_n}/{} failed_closed={failed_n}",
            &bhash_str[..12],
            results.len()
        );
        snapshots.push(BlockFxSnapshotReport {
            block_number: bnum,
            block_hash: bhash_str,
            parent_hash,
            timestamp,
            pinned_hash_matched,
            rpc_chain_id_verified: rpc_chain_id,
            base_fee_per_gas_wei: base_fee_opt,
            assets_evaluated: results.len(),
            assets_verified: verified_n,
            assets_failed_closed: failed_n,
            results,
        });
    }

    // Build cross-block stability summaries per asset.
    let mut asset_summaries: Vec<AssetStabilitySummary> = Vec::new();
    for asset in &borrowable {
        let mut verified_cnt = 0usize;
        let mut failed_cnt = 0usize;
        let mut medians: Vec<U256> = Vec::new();
        let mut cons_maxes: Vec<U256> = Vec::new();
        let mut max_spread: Option<u64> = None;
        let mut max_intra: Option<u64> = None;
        let mut max_disp: Option<u64> = None;
        let mut replay_ok_cnt = 0usize;
        let mut pool_acc: BTreeMap<String, (usize, usize)> = BTreeMap::new();

        for snap in &snapshots {
            if let Some(r) = snap
                .results
                .iter()
                .find(|r| r.asset.address == asset.address)
            {
                for pd in &r.pool_diagnostics {
                    let e = pool_acc.entry(pd.pool.clone()).or_insert((0, 0));
                    e.1 += 1;
                    if pd.accepted {
                        e.0 += 1;
                    }
                }
                if r.status == "VERIFIED" {
                    verified_cnt += 1;
                    if r.offline_replay_verified {
                        replay_ok_cnt += 1;
                    }
                    if let Some(fx) = &r.block_fx_rate {
                        medians.push(fx.quote_raw_per_whole_base);
                        cons_maxes.push(fx.conservative_max_quote_raw_per_whole_base);
                        if let Some(s) = bps_diff_u256(
                            fx.conservative_max_quote_raw_per_whole_base,
                            fx.quote_raw_per_whole_base,
                            fx.quote_raw_per_whole_base,
                        ) {
                            max_spread = Some(max_spread.unwrap_or(0).max(s));
                        }
                        if let Some(imp) = fx.intra_pool_max_impact_bps {
                            max_intra = Some(max_intra.unwrap_or(0).max(imp));
                        }
                        max_disp = Some(max_disp.unwrap_or(0).max(fx.cross_pool_dispersion_bps));
                    }
                } else {
                    failed_cnt += 1;
                }
            }
        }

        let med_min = medians.iter().copied().min();
        let med_max = medians.iter().copied().max();
        let med_drift = match (med_min, med_max) {
            (Some(lo), Some(hi)) => bps_diff_u256(hi, lo, lo),
            _ => None,
        };
        let cons_min = cons_maxes.iter().copied().min();
        let cons_max = cons_maxes.iter().copied().max();
        let classification =
            classify_asset_stability(snapshots.len(), verified_cnt, med_drift, max_spread)
                .to_string();

        let pool_acceptance_counts = pool_acc
            .into_iter()
            .map(|(k, (acc, tot))| (k, format!("{acc}/{tot}")))
            .collect();

        asset_summaries.push(AssetStabilitySummary {
            symbol: asset.symbol.clone(),
            address: asset.address.to_string(),
            decimals: asset.decimals,
            total_blocks: snapshots.len(),
            blocks_verified: verified_cnt,
            blocks_failed_closed: failed_cnt,
            evidence_classification: classification,
            median_rate_min: med_min.map(|v| v.to_string()),
            median_rate_max: med_max.map(|v| v.to_string()),
            median_cross_block_drift_bps: med_drift,
            conservative_max_rate_min: cons_min.map(|v| v.to_string()),
            conservative_max_rate_max: cons_max.map(|v| v.to_string()),
            max_conservative_over_median_spread_bps: max_spread,
            max_intra_pool_impact_bps_across_blocks: max_intra,
            max_cross_pool_dispersion_bps_across_blocks: max_disp,
            pool_acceptance_counts,
            offline_replay_matches: replay_ok_cnt,
            offline_replay_expected: verified_cnt,
        });
    }

    let report = MultiBlockFxValidationReport {
        chain_id: BASE_CHAIN_ID,
        registry_chain_id_verified: reg_chain_id,
        phase: "0.8.0.2.10.1".to_string(),
        title: "Multi-Block Historical FX Validation — Full-Struct Replay Hardened (Base Mainnet)"
            .to_string(),
        rpc_url_redacted: redact_url(&rpc_url),
        blocks_requested: blocks,
        blocks_completed: snapshots.len(),
        stability_policy: format!(
            "HEURISTIC ONLY (not a market-wide stability guarantee): STABLE_VERIFIED requires verified on all sampled blocks, median cross-block drift <= {STABILITY_DRIFT_LIMIT_BPS} bps, and max conservative-over-median spread <= {STABILITY_CONSERVATIVE_SPREAD_LIMIT_BPS} bps. Interpret strictly using actual block timestamps and count."
        ),
        price_source_independence_note: "Distinct pool contracts (e.g., multiple Uniswap V3 fee tiers on the same protocol/pair) share correlated on-chain arbitrage flow and protocol/RPC dependencies; they are NOT genuinely independent price sources such as external oracles or separate venues.".to_string(),
        cost_provenance_disclosure: "Historical Base blocks using CostProvenance::HypotheticalScenario for example conversions; not actual executed trade costs.".to_string(),
        no_interpolation_guarantee: "No interpolation or carrying forward stale FX rates across blocks. Each block is independently verified and replayed with exact full-struct BlockFxRate equality from its own recorded FxPoolQuote evidence.".to_string(),
        all_offline_replays_full_struct_verified: all_replays_ok,
        asset_summaries,
        snapshots,
        safety_state: SafetyState {
            dry_run: true,
            research_mode: true,
            deployed_capital_inr: 0,
            live_broadcasting: false,
        },
    };

    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(&output, serde_json::to_string_pretty(&report)?)?;
    println!(
        "Phase 0.8.0.2.10.1 complete: blocks={}/{} all_offline_replays_full_struct_verified={}",
        report.blocks_completed,
        report.blocks_requested.len(),
        report.all_offline_replays_full_struct_verified
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::fx_evidence::FxError;

    fn weth() -> AssetIdentity {
        AssetIdentity {
            chain_id: BASE_CHAIN_ID,
            symbol: "WETH".to_string(),
            address: Address::from_str("0x4200000000000000000000000000000000000006").unwrap(),
            decimals: 18,
        }
    }

    fn usdc() -> AssetIdentity {
        AssetIdentity {
            chain_id: BASE_CHAIN_ID,
            symbol: "USDC".to_string(),
            address: Address::from_str("0x833589fcd6edb6e08f4c7c32d4f71b54bda02913").unwrap(),
            decimals: 6,
        }
    }

    fn mk_q(pool_b: u8, block: u64, hash_b: u8, ain: u128, aout: u128) -> FxPoolQuote {
        FxPoolQuote {
            chain_id: BASE_CHAIN_ID,
            block_number: block,
            block_hash: B256::repeat_byte(hash_b),
            pool: Address::repeat_byte(pool_b),
            protocol: "UniswapV3".to_string(),
            base_asset: weth(),
            quote_asset: usdc(),
            amount_in_base_wei: ain,
            amount_out_quote_raw: aout,
            provenance: FxQuoteProvenance::ExactBlockRpcQuoter,
        }
    }

    #[test]
    fn test_rejects_stale_block_wrong_hash_missing_malformed_and_inconsistent_quotes() {
        let b1 = 75_917_691u64;
        let h1 = B256::repeat_byte(0x11);
        let h2 = B256::repeat_byte(0x22);

        // Stale quote from b1 rejected for b1+1 (never carried forward).
        let q1 = mk_q(1, b1, 0x11, SMALL_PROBE_WETH_WEI, 20_000_000);
        let q2 = mk_q(2, b1, 0x11, SMALL_PROBE_WETH_WEI, 20_100_000);
        assert_eq!(
            derive_block_fx_rate(
                BASE_CHAIN_ID,
                b1 + 1,
                h1,
                &weth(),
                &usdc(),
                &[q1.clone(), q2.clone()]
            ),
            Err(FxError::BlockMismatch {
                expected: b1 + 1,
                got: b1
            })
        );

        // Wrong block hash rejected.
        assert_eq!(
            derive_block_fx_rate(
                BASE_CHAIN_ID,
                b1,
                h2,
                &weth(),
                &usdc(),
                &[q1.clone(), q2.clone()]
            ),
            Err(FxError::BlockHashMismatch {
                expected: h2,
                got: h1
            })
        );

        // Missing / insufficient pools (< 2) fails closed.
        assert_eq!(
            derive_block_fx_rate(BASE_CHAIN_ID, b1, h1, &weth(), &usdc(), &[q1.clone()]),
            Err(FxError::InsufficientPools {
                got: 1,
                required: 2
            })
        );

        // Malformed / zero-output quote rejected.
        let zero_q = mk_q(2, b1, 0x11, SMALL_PROBE_WETH_WEI, 0);
        assert_eq!(
            derive_block_fx_rate(
                BASE_CHAIN_ID,
                b1,
                h1,
                &weth(),
                &usdc(),
                &[q1.clone(), zero_q]
            ),
            Err(FxError::ZeroQuoteAmount)
        );

        // Inconsistent provenance rejected.
        let mut bad_prov = q2.clone();
        bad_prov.provenance = FxQuoteProvenance::Identity;
        assert_eq!(
            derive_block_fx_rate(BASE_CHAIN_ID, b1, h1, &weth(), &usdc(), &[q1, bad_prov]),
            Err(FxError::InvalidProvenance)
        );
    }

    #[test]
    fn test_replay_determinism_under_quote_reordering() {
        let b1 = 75_918_691u64;
        let h1 = B256::repeat_byte(0x33);
        let q1s = mk_q(1, b1, 0x33, SMALL_PROBE_WETH_WEI, 20_000_000);
        let q1l = mk_q(1, b1, 0x33, LARGE_PROBE_WETH_WEI, 100_500_000);
        let q2s = mk_q(2, b1, 0x33, SMALL_PROBE_WETH_WEI, 20_100_000);
        let q2l = mk_q(2, b1, 0x33, LARGE_PROBE_WETH_WEI, 100_400_000);

        let fx_a = derive_block_fx_rate(
            BASE_CHAIN_ID,
            b1,
            h1,
            &weth(),
            &usdc(),
            &[q1s.clone(), q1l.clone(), q2s.clone(), q2l.clone()],
        )
        .unwrap();
        let fx_b = derive_block_fx_rate(
            BASE_CHAIN_ID,
            b1,
            h1,
            &weth(),
            &usdc(),
            &[q2l, q1l, q2s, q1s],
        )
        .unwrap();
        assert_eq!(fx_a.quote_raw_per_whole_base, fx_b.quote_raw_per_whole_base);
        assert_eq!(
            fx_a.conservative_max_quote_raw_per_whole_base,
            fx_b.conservative_max_quote_raw_per_whole_base
        );
        assert_eq!(fx_a.source_pools, fx_b.source_pools);
        assert_eq!(
            fx_a.cross_pool_dispersion_bps,
            fx_b.cross_pool_dispersion_bps
        );
    }

    #[test]
    fn test_offline_replay_rejects_any_field_mismatch() {
        use shared::fx_evidence::FxDirection;

        let b1 = 75_918_691u64;
        let h1 = B256::repeat_byte(0x33);
        let quotes = vec![
            mk_q(1, b1, 0x33, SMALL_PROBE_WETH_WEI, 20_000_000),
            mk_q(1, b1, 0x33, LARGE_PROBE_WETH_WEI, 100_500_000),
            mk_q(2, b1, 0x33, SMALL_PROBE_WETH_WEI, 20_100_000),
            mk_q(2, b1, 0x33, LARGE_PROBE_WETH_WEI, 100_400_000),
        ];
        let valid_fx =
            derive_block_fx_rate(BASE_CHAIN_ID, b1, h1, &weth(), &usdc(), &quotes).unwrap();

        // Exact match passes.
        assert!(
            verify_offline_replay(BASE_CHAIN_ID, b1, h1, &weth(), &usdc(), &quotes, &valid_fx)
                .unwrap()
        );

        // chain_id mismatch fails.
        let mut bad_chain = valid_fx.clone();
        bad_chain.chain_id = 1;
        assert!(!verify_offline_replay(
            BASE_CHAIN_ID,
            b1,
            h1,
            &weth(),
            &usdc(),
            &quotes,
            &bad_chain
        )
        .unwrap());

        // block_number mismatch fails.
        let mut bad_block = valid_fx.clone();
        bad_block.block_number = b1 + 1;
        assert!(!verify_offline_replay(
            BASE_CHAIN_ID,
            b1,
            h1,
            &weth(),
            &usdc(),
            &quotes,
            &bad_block
        )
        .unwrap());

        // Block hash mismatch fails.
        let mut bad_hash = valid_fx.clone();
        bad_hash.block_hash = B256::repeat_byte(0x44);
        assert!(!verify_offline_replay(
            BASE_CHAIN_ID,
            b1,
            h1,
            &weth(),
            &usdc(),
            &quotes,
            &bad_hash
        )
        .unwrap());

        // Base asset identity mismatch fails.
        let mut bad_base = valid_fx.clone();
        bad_base.base_asset.address = Address::repeat_byte(0x99);
        assert!(!verify_offline_replay(
            BASE_CHAIN_ID,
            b1,
            h1,
            &weth(),
            &usdc(),
            &quotes,
            &bad_base
        )
        .unwrap());

        // Quote asset identity mismatch fails.
        let mut bad_quote = valid_fx.clone();
        bad_quote.quote_asset.symbol = "FAKE".to_string();
        assert!(!verify_offline_replay(
            BASE_CHAIN_ID,
            b1,
            h1,
            &weth(),
            &usdc(),
            &quotes,
            &bad_quote
        )
        .unwrap());

        // Direction mismatch fails.
        let mut bad_dir = valid_fx.clone();
        bad_dir.direction = FxDirection::IdentityOneToOne;
        assert!(
            !verify_offline_replay(BASE_CHAIN_ID, b1, h1, &weth(), &usdc(), &quotes, &bad_dir)
                .unwrap()
        );

        // quote_raw_per_whole_base (median) mismatch fails.
        let mut bad_median = valid_fx.clone();
        bad_median.quote_raw_per_whole_base += U256::from(1u8);
        assert!(!verify_offline_replay(
            BASE_CHAIN_ID,
            b1,
            h1,
            &weth(),
            &usdc(),
            &quotes,
            &bad_median
        )
        .unwrap());

        // conservative_max_quote_raw_per_whole_base mismatch fails.
        let mut bad_cons = valid_fx.clone();
        bad_cons.conservative_max_quote_raw_per_whole_base += U256::from(1u8);
        assert!(!verify_offline_replay(
            BASE_CHAIN_ID,
            b1,
            h1,
            &weth(),
            &usdc(),
            &quotes,
            &bad_cons
        )
        .unwrap());

        // source_pools mismatch fails.
        let mut bad_pools = valid_fx.clone();
        bad_pools.source_pools.reverse();
        assert!(!verify_offline_replay(
            BASE_CHAIN_ID,
            b1,
            h1,
            &weth(),
            &usdc(),
            &quotes,
            &bad_pools
        )
        .unwrap());

        // Intra-pool max impact mismatch fails.
        let mut bad_impact = valid_fx.clone();
        bad_impact.intra_pool_max_impact_bps = Some(999);
        assert!(!verify_offline_replay(
            BASE_CHAIN_ID,
            b1,
            h1,
            &weth(),
            &usdc(),
            &quotes,
            &bad_impact
        )
        .unwrap());

        // pool_rates_sorted mismatch fails.
        let mut bad_sorted = valid_fx.clone();
        bad_sorted.pool_rates_sorted.reverse();
        assert!(!verify_offline_replay(
            BASE_CHAIN_ID,
            b1,
            h1,
            &weth(),
            &usdc(),
            &quotes,
            &bad_sorted
        )
        .unwrap());

        // cross_pool_dispersion_bps mismatch fails.
        let mut bad_disp = valid_fx.clone();
        bad_disp.cross_pool_dispersion_bps += 1;
        assert!(!verify_offline_replay(
            BASE_CHAIN_ID,
            b1,
            h1,
            &weth(),
            &usdc(),
            &quotes,
            &bad_disp
        )
        .unwrap());

        // method mismatch fails.
        let mut bad_method = valid_fx.clone();
        bad_method.method = "tampered".to_string();
        assert!(!verify_offline_replay(
            BASE_CHAIN_ID,
            b1,
            h1,
            &weth(),
            &usdc(),
            &quotes,
            &bad_method
        )
        .unwrap());
    }

    #[test]
    fn test_stability_classification_distinguishes_all_states() {
        assert_eq!(
            classify_asset_stability(5, 5, Some(12), Some(136)),
            "STABLE_VERIFIED"
        );
        assert_eq!(
            classify_asset_stability(5, 5, Some(650), Some(100)),
            "VOLATILE_OR_DISPERSED"
        );
        assert_eq!(
            classify_asset_stability(5, 3, Some(10), Some(50)),
            "PARTIAL_UNRELIABLE"
        );
        assert_eq!(
            classify_asset_stability(5, 0, None, None),
            "UNAVAILABLE_FAILED_CLOSED"
        );
    }
}
