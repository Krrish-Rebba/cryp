use alloy::eips::BlockId;
use alloy::primitives::{Address, B256};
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
use std::collections::HashMap;
use std::path::PathBuf;
use std::str::FromStr;

const BASE_CHAIN_ID: u64 = 8453;
const DEFAULT_RPC_URL: &str = "https://base-mainnet.public.blastapi.io";
const SMALL_PROBE_WETH_WEI: u128 = 10_000_000_000_000_000; // 0.01 WETH
const LARGE_PROBE_WETH_WEI: u128 = 50_000_000_000_000_000; // 0.05 WETH
const EXAMPLE_L2_GAS: u64 = 421_546; // From Phase 0.8.0.2.8.1 UniV2->AeroCL successful backrun
const EXAMPLE_L1_FEE_WEI: u128 = 1_207_094_229;

#[derive(Debug, Deserialize)]
struct RegistryReport {
    chain_id: Option<u64>,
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

#[derive(Debug, Serialize)]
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

#[derive(Debug, Serialize)]
struct AssetFxResult {
    asset: AssetIdentity,
    status: String,
    error: Option<String>,
    block_fx_rate: Option<BlockFxRate>,
    example_cost_conversion_estimated: Option<serde_json::Value>,
    quote_attempts: usize,
    quote_successes: usize,
    quote_failures: usize,
    pool_diagnostics: Vec<PoolDiagnostic>,
}

#[derive(Debug, Serialize)]
struct FxValidationReport {
    chain_id: u64,
    rpc_chain_id_verified: u64,
    registry_chain_id_verified: u64,
    phase: String,
    title: String,
    rpc_url_redacted: String,
    block_number: u64,
    block_hash: String,
    base_fee_per_gas_wei: Option<u128>,
    assets_evaluated: usize,
    assets_verified: usize,
    assets_failed_closed: usize,
    cost_provenance_disclosure: String,
    results: Vec<AssetFxResult>,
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

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let mut rpc_url = DEFAULT_RPC_URL.to_string();
    let mut registry =
        PathBuf::from("reports/phase_0_8_0_2_5_1_expanded_market_universe_corrected.json");
    let mut output = PathBuf::from("reports/phase_0_8_0_2_9_1_fx_cost_validation_corrected.json");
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
            other => bail!("Unknown arg: {other}"),
        }
        i += 1;
    }

    let reg: RegistryReport = serde_json::from_str(&std::fs::read_to_string(&registry)?)?;
    // 0.8.0.2.9.4: Validate registry chain_id and live RPC eth_chainId BEFORE accepting snapshot.
    let reg_chain_id = reg
        .chain_id
        .context("Registry JSON missing required chain_id field")?;
    if reg_chain_id != BASE_CHAIN_ID {
        bail!("Registry chain_id mismatch: got {reg_chain_id}, expected {BASE_CHAIN_ID}");
    }

    let provider = ProviderBuilder::new().on_http(rpc_url.parse()?);
    let rpc_chain_id = provider.get_chain_id().await?;
    if rpc_chain_id != BASE_CHAIN_ID {
        bail!("RPC eth_chainId mismatch: got {rpc_chain_id}, expected {BASE_CHAIN_ID}");
    }

    let bnum = reg.snapshot_block;
    let blk: serde_json::Value = provider
        .raw_request(
            "eth_getBlockByNumber".into(),
            serde_json::json!([format!("0x{bnum:x}"), false]),
        )
        .await?;
    let bhash_str = blk["hash"].as_str().context("missing hash")?.to_string();
    let bhash = B256::from_str(&bhash_str)?;
    let bid = BlockId::Hash(bhash.into());
    let base_fee_opt = blk["baseFeePerGas"]
        .as_str()
        .and_then(|s| s.strip_prefix("0x"))
        .and_then(|h| u128::from_str_radix(h, 16).ok());
    let example_total_eth_cost_wei = base_fee_opt
        .and_then(|bf| bf.checked_mul(EXAMPLE_L2_GAS as u128))
        .and_then(|l2| l2.checked_add(EXAMPLE_L1_FEE_WEI));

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
            verified_n += 1;
            results.push(AssetFxResult {
                asset: asset.clone(),
                status: "VERIFIED".to_string(),
                error: None,
                block_fx_rate: Some(fx),
                example_cost_conversion_estimated: ex,
                quote_attempts: 0,
                quote_successes: 0,
                quote_failures: 0,
                pool_diagnostics: Vec::new(),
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
                verified_n += 1;
                results.push(AssetFxResult {
                    asset: asset.clone(),
                    status: "VERIFIED".to_string(),
                    error: None,
                    block_fx_rate: Some(fx),
                    example_cost_conversion_estimated: ex,
                    quote_attempts: q_att,
                    quote_successes: q_ok,
                    quote_failures: q_fail,
                    pool_diagnostics,
                });
            }
            Err(e) => {
                failed_n += 1;
                results.push(AssetFxResult {
                    asset: asset.clone(),
                    status: "FAILED_CLOSED".to_string(),
                    error: Some(e.to_string()),
                    block_fx_rate: None,
                    example_cost_conversion_estimated: None,
                    quote_attempts: q_att,
                    quote_successes: q_ok,
                    quote_failures: q_fail,
                    pool_diagnostics,
                });
            }
        }
    }

    let report = FxValidationReport {
        chain_id: BASE_CHAIN_ID,
        rpc_chain_id_verified: rpc_chain_id,
        registry_chain_id_verified: reg_chain_id,
        phase: "0.8.0.2.9.1".to_string(),
        title: "Hardened Block-Specific FX & Cost-Model Validation (Snapshot 75919691)".to_string(),
        rpc_url_redacted: redact_url(&rpc_url),
        block_number: bnum,
        block_hash: bhash_str,
        base_fee_per_gas_wei: base_fee_opt,
        assets_evaluated: results.len(),
        assets_verified: verified_n,
        assets_failed_closed: failed_n,
        cost_provenance_disclosure: "Single historical snapshot (75919691) using CostProvenance::HypotheticalScenario for example conversions (both median-ceil and conservative-max-pool-ceil recorded).".to_string(),
        results,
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
        "Phase 0.8.0.2.9.1 complete: chain_id={rpc_chain_id} verified={}/{} failed_closed={}",
        report.assets_verified, report.assets_evaluated, report.assets_failed_closed
    );
    Ok(())
}
