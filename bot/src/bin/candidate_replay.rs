use alloy::eips::{BlockId, BlockNumberOrTag};
use alloy::primitives::{Address, Bytes, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::rpc::types::BlockTransactionsKind;
use alloy::sol;
use anyhow::{Context, Result};
use shared::calldata::{compute_min_onchain_profit_from_pct, encode_execute_arbitrage_multi};
use shared::config::SystemConfig;
use shared::tax::evaluate_inr_profitability_exact_fee_wei;
use shared::types::{FilteredCandidateRecord, SwapLegSpec};
use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::str::FromStr;

const REPLAY_ESTIMATED_L2_GAS_UNITS: u128 = 350_000;
const ORACLE_MAX_STALENESS_SECS: u64 = 3600;

sol! {
    #[sol(rpc)]
    interface IGasPriceOracle {
        function getL1Fee(bytes memory _data) external view returns (uint256);
    }

    #[sol(rpc)]
    interface IAggregatorV3 {
        function decimals() external view returns (uint8);
        function latestRoundData()
            external
            view
            returns (
                uint80 roundId,
                int256 answer,
                uint256 startedAt,
                uint256 updatedAt,
                uint80 answeredInRound
            );
    }

    #[sol(rpc)]
    interface IBalancerVaultFee {
        function getProtocolFeesCollector() external view returns (address);
    }

    #[sol(rpc)]
    interface IProtocolFeesCollector {
        function getFlashLoanFeePercentage() external view returns (uint256);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputProvenance {
    HistoricallyObserved,
    HistoricallyReconstructed,
    PartiallyHistorical,
    ConfiguredAssumption,
    Estimated,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplayCompleteness {
    HistoricallyComplete,
    Estimated,
    Incomplete,
}

impl ReplayCompleteness {
    fn as_str(self) -> &'static str {
        match self {
            ReplayCompleteness::HistoricallyComplete => "HistoricallyComplete",
            ReplayCompleteness::Estimated => "Estimated",
            ReplayCompleteness::Incomplete => "Incomplete",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedCandidate {
    block_number: u64,
    symbol: String,
    direction_label: String,
    base_token: Option<Address>,
    quote_token: Option<Address>,
    leg1: Option<SwapLegSpec>,
    leg2: Option<SwapLegSpec>,
    loan_wei: u128,
    expected_final_wei: u128,
    gross_wei: u128,
}

#[derive(Debug, Clone, PartialEq)]
struct HistoricalOracleReading {
    round_id: u128,
    answer: i128,
    decimals: u8,
    updated_at: u64,
    block_timestamp: u64,
    eth_usd: f64,
    usd_inr_configured: f64,
    eth_inr_rate: f64,
}

#[derive(Debug, Clone, PartialEq)]
struct CandidateReplayRow {
    block_number: u64,
    symbol: String,
    direction_label: String,
    calldata_len: Option<usize>,
    calldata_nonzero_bytes: Option<usize>,
    calldata_provenance: InputProvenance,
    base_fee_wei: Option<u128>,
    base_fee_provenance: InputProvenance,
    priority_fee_wei: Option<u128>,
    priority_fee_provenance: InputProvenance,
    l2_gas_units: Option<u128>,
    l2_gas_provenance: InputProvenance,
    l2_gas_inr: Option<f64>,
    l1_data_fee_inr: Option<f64>,
    l1_fee_provenance: InputProvenance,
    flash_fee_pct_1e18: Option<U256>,
    flash_loan_fee_inr: Option<f64>,
    flash_fee_provenance: InputProvenance,
    eth_usd_provenance: InputProvenance,
    usd_inr_provenance: InputProvenance,
    eth_inr_rate: Option<f64>,
    inr_conversion_provenance: InputProvenance,
    oracle_reading: Option<HistoricalOracleReading>,
    gross_inr: Option<f64>,
    dex_fees_inr: &'static str,
    tax_inr: Option<f64>,
    net_inr: Option<f64>,
    completeness: ReplayCompleteness,
    estimate_notes: Vec<&'static str>,
    missing_fields: Vec<&'static str>,
}

fn reconstruct_arbitrage_calldata(
    cand: &ParsedCandidate,
    flash_fee_pct_1e18: U256,
    min_net_profit_inr: f64,
    eth_inr_rate: f64,
) -> Result<Bytes> {
    let base_token = cand
        .base_token
        .context("Missing base_token for calldata reconstruction")?;
    let quote_token = cand
        .quote_token
        .context("Missing quote_token for calldata reconstruction")?;
    let leg1 = cand
        .leg1
        .context("Missing leg1 for calldata reconstruction")?;
    let leg2 = cand
        .leg2
        .context("Missing leg2 for calldata reconstruction")?;
    let min_onchain_profit = compute_min_onchain_profit_from_pct(
        cand.loan_wei,
        flash_fee_pct_1e18,
        min_net_profit_inr,
        eth_inr_rate,
    )?;
    encode_execute_arbitrage_multi(
        base_token,
        cand.loan_wei,
        leg1,
        leg2,
        quote_token,
        min_onchain_profit,
    )
}

fn validate_historical_oracle_round(
    round_id: u128,
    answer: i128,
    decimals: u8,
    updated_at: u64,
    block_timestamp: u64,
    usd_inr_rate: f64,
) -> Option<HistoricalOracleReading> {
    if round_id == 0
        || answer <= 0
        || updated_at == 0
        || !usd_inr_rate.is_finite()
        || usd_inr_rate <= 0.0
    {
        return None;
    }
    if block_timestamp < updated_at
        || block_timestamp.saturating_sub(updated_at) > ORACLE_MAX_STALENESS_SECS
    {
        return None;
    }
    let scale = 10_f64.powi(decimals as i32);
    let eth_usd = answer as f64 / scale;
    let eth_inr_rate = eth_usd * usd_inr_rate;
    if !eth_inr_rate.is_finite() || eth_inr_rate <= 0.0 {
        return None;
    }
    Some(HistoricalOracleReading {
        round_id,
        answer,
        decimals,
        updated_at,
        block_timestamp,
        eth_usd,
        usd_inr_configured: usd_inr_rate,
        eth_inr_rate,
    })
}

fn extract_field<'a>(chunk: &'a str, key: &str) -> Option<&'a str> {
    let pat = format!("{key}: ");
    let start = chunk.find(&pat)? + pat.len();
    let rest = &chunk[start..];
    if let Some(stripped) = rest.strip_prefix('"') {
        let end = stripped.find('"')?;
        Some(&stripped[..end])
    } else {
        let end = rest.find([',', '}']).unwrap_or(rest.len());
        Some(rest[..end].trim())
    }
}

fn parse_candidates_from_log(content: &str) -> Vec<ParsedCandidate> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();

    // 1. Prefer full FILTERED_CANDIDATE_JSON records (preserves tokens and swap legs)
    for line in content.lines() {
        if let Some(idx) = line.find("FILTERED_CANDIDATE_JSON=") {
            let json_str = line[idx + "FILTERED_CANDIDATE_JSON=".len()..].trim();
            if let Ok(rec) = serde_json::from_str::<FilteredCandidateRecord>(json_str) {
                if seen.insert((
                    rec.block_number,
                    rec.symbol.clone(),
                    rec.direction_label.clone(),
                    rec.loan_wei,
                )) {
                    out.push(ParsedCandidate {
                        block_number: rec.block_number,
                        symbol: rec.symbol,
                        direction_label: rec.direction_label,
                        base_token: Some(rec.base_token),
                        quote_token: Some(rec.quote_token),
                        leg1: Some(rec.leg1),
                        leg2: Some(rec.leg2),
                        loan_wei: rec.loan_wei,
                        expected_final_wei: rec.expected_final_wei,
                        gross_wei: rec.gross_wei,
                    });
                }
            }
        }
    }

    // 2. Fallback for legacy FilteredCandidateRecord Debug lines (route fields remain None -> Incomplete)
    let mut cursor = 0_usize;
    let needle = "FilteredCandidateRecord {";
    while let Some(pos) = content[cursor..].find(needle) {
        let abs_start = cursor + pos + needle.len();
        let Some(end_rel) = content[abs_start..].find('}') else {
            break;
        };
        let chunk = &content[abs_start..abs_start + end_rel];
        cursor = abs_start + end_rel + 1;

        let Some(block_number) = extract_field(chunk, "block_number").and_then(|s| s.parse().ok())
        else {
            continue;
        };
        let Some(symbol) = extract_field(chunk, "symbol").map(|s| s.to_string()) else {
            continue;
        };
        let direction_label = extract_field(chunk, "direction_label")
            .unwrap_or("UNKNOWN")
            .to_string();
        let Some(loan_wei) = extract_field(chunk, "loan_wei").and_then(|s| s.parse().ok()) else {
            continue;
        };
        let Some(expected_final_wei) =
            extract_field(chunk, "expected_final_wei").and_then(|s| s.parse().ok())
        else {
            continue;
        };
        let Some(gross_wei) = extract_field(chunk, "gross_wei").and_then(|s| s.parse().ok()) else {
            continue;
        };

        if seen.insert((
            block_number,
            symbol.clone(),
            direction_label.clone(),
            loan_wei,
        )) {
            out.push(ParsedCandidate {
                block_number,
                symbol,
                direction_label,
                base_token: None,
                quote_token: None,
                leg1: None,
                leg2: None,
                loan_wei,
                expected_final_wei,
                gross_wei,
            });
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn build_replay_row(
    cand: &ParsedCandidate,
    calldata_len: Option<usize>,
    calldata_nonzero_bytes: Option<usize>,
    base_fee_wei: Option<u128>,
    observed_priority_fee_wei: Option<u128>,
    observed_gas_units: Option<u128>,
    l1_fee_wei: Option<u128>,
    oracle: Option<&HistoricalOracleReading>,
    flash_fee_pct_1e18: Option<U256>,
    min_net_profit_inr: f64,
) -> CandidateReplayRow {
    let mut missing = Vec::new();
    let calldata_provenance = if calldata_len.is_some() {
        InputProvenance::HistoricallyReconstructed
    } else {
        missing.push("reconstructed_calldata");
        InputProvenance::Unknown
    };
    let base_fee_provenance = if base_fee_wei.is_some() {
        InputProvenance::HistoricallyObserved
    } else {
        missing.push("base_fee");
        InputProvenance::Unknown
    };
    let priority_fee_provenance = if observed_priority_fee_wei.is_some() {
        InputProvenance::HistoricallyObserved
    } else {
        missing.push("priority_fee");
        InputProvenance::Unknown
    };
    let (l2_gas_units, l2_gas_provenance) = if let Some(obs) = observed_gas_units {
        (Some(obs), InputProvenance::HistoricallyObserved)
    } else {
        (
            Some(REPLAY_ESTIMATED_L2_GAS_UNITS),
            InputProvenance::Estimated,
        )
    };
    let l1_fee_provenance = if l1_fee_wei.is_some() && calldata_len.is_some() {
        InputProvenance::HistoricallyReconstructed
    } else {
        missing.push("l1_data_fee");
        InputProvenance::Unknown
    };
    let (eth_usd_provenance, usd_inr_provenance, inr_conversion_provenance) = if oracle.is_some() {
        (
            InputProvenance::HistoricallyObserved,
            InputProvenance::ConfiguredAssumption,
            InputProvenance::PartiallyHistorical,
        )
    } else {
        missing.push("historical_eth_usd_oracle");
        (
            InputProvenance::Unknown,
            InputProvenance::ConfiguredAssumption,
            InputProvenance::Unknown,
        )
    };
    let flash_fee_provenance = if flash_fee_pct_1e18.is_some() {
        InputProvenance::HistoricallyObserved
    } else {
        missing.push("historical_flash_fee");
        InputProvenance::Unknown
    };

    let eth_inr_opt = oracle.map(|o| o.eth_inr_rate);
    let effective_gas_price =
        base_fee_wei.map(|bf| bf.saturating_add(observed_priority_fee_wei.unwrap_or(0)));
    let l2_gas_wei = match (l2_gas_units, effective_gas_price) {
        (Some(units), Some(gp)) => Some(units.saturating_mul(gp)),
        _ => None,
    };
    let flash_fee_wei = flash_fee_pct_1e18.map(|pct| {
        let num = U256::from(cand.loan_wei).saturating_mul(pct);
        let denom = U256::from(1_000_000_000_000_000_000_u128);
        (num / denom).try_into().unwrap_or(u128::MAX)
    });

    let gross_inr = eth_inr_opt.map(|r| (cand.gross_wei as f64 / 1e18_f64) * r);
    let l2_gas_inr = match (l2_gas_wei, eth_inr_opt) {
        (Some(g), Some(r)) => Some((g as f64 / 1e18_f64) * r),
        _ => None,
    };
    let l1_data_fee_inr = match (l1_fee_wei, eth_inr_opt) {
        (Some(l1), Some(r)) => Some((l1 as f64 / 1e18_f64) * r),
        _ => None,
    };
    let flash_loan_fee_inr = match (flash_fee_wei, eth_inr_opt) {
        (Some(f), Some(r)) => Some((f as f64 / 1e18_f64) * r),
        _ => None,
    };

    let has_all_historical_inputs = calldata_len.is_some()
        && base_fee_wei.is_some()
        && l1_fee_wei.is_some()
        && oracle.is_some()
        && flash_fee_pct_1e18.is_some();

    let mut estimate_notes = Vec::new();
    let (tax_inr, net_inr, completeness) = if has_all_historical_inputs {
        let r = eth_inr_opt.unwrap();
        let total_gas_wei = l2_gas_wei.unwrap().saturating_add(l1_fee_wei.unwrap());
        let flash_wei = flash_fee_wei.unwrap();
        let eval = evaluate_inr_profitability_exact_fee_wei(
            cand.loan_wei,
            cand.expected_final_wei,
            flash_wei,
            true,
            0,
            total_gas_wei,
            r,
            min_net_profit_inr,
        );

        if observed_gas_units.is_none() {
            estimate_notes.push("l2_gas=350k_static_estimate");
        }
        if observed_priority_fee_wei.is_none() {
            estimate_notes.push("priority_fee=unknown_omitted_0_optimistic");
        }
        estimate_notes.push("usd_inr=configured_assumption");

        let status = if observed_gas_units.is_some() && observed_priority_fee_wei.is_some() {
            ReplayCompleteness::HistoricallyComplete
        } else {
            ReplayCompleteness::Estimated
        };
        (
            Some(eval.tax_liability_inr),
            Some(eval.true_net_profit_inr),
            status,
        )
    } else {
        (None, None, ReplayCompleteness::Incomplete)
    };

    CandidateReplayRow {
        block_number: cand.block_number,
        symbol: cand.symbol.clone(),
        direction_label: cand.direction_label.clone(),
        calldata_len,
        calldata_nonzero_bytes,
        calldata_provenance,
        base_fee_wei,
        base_fee_provenance,
        priority_fee_wei: observed_priority_fee_wei,
        priority_fee_provenance,
        l2_gas_units,
        l2_gas_provenance,
        l2_gas_inr,
        l1_data_fee_inr,
        l1_fee_provenance,
        flash_fee_pct_1e18,
        flash_loan_fee_inr,
        flash_fee_provenance,
        eth_usd_provenance,
        usd_inr_provenance,
        eth_inr_rate: eth_inr_opt,
        inr_conversion_provenance,
        oracle_reading: oracle.cloned(),
        gross_inr,
        dex_fees_inr: "included_in_quote",
        tax_inr,
        net_inr,
        completeness,
        estimate_notes,
        missing_fields: missing,
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = env::args().collect();
    let log_path = args
        .windows(2)
        .find(|w| w[0] == "--log")
        .map(|w| w[1].clone())
        .context("Usage: candidate_replay --log <shadow_log_path>")?;

    let raw_bytes =
        fs::read(&log_path).with_context(|| format!("Failed to read log file: {log_path}"))?;
    let content = if raw_bytes.starts_with(&[0xFF, 0xFE]) {
        let u16s: Vec<u16> = raw_bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&u16s)
    } else {
        String::from_utf8_lossy(&raw_bytes).into_owned()
    };

    let candidates = parse_candidates_from_log(&content);
    println!(
        "Parsed {} unique candidates from {}",
        candidates.len(),
        log_path
    );
    if candidates.is_empty() {
        return Ok(());
    }

    let cfg = SystemConfig::from_env()?;
    let url = cfg.rpc_url.parse().context("Invalid RPC_URL")?;
    let provider = ProviderBuilder::new().on_http(url);
    let oracle_addr =
        Address::from_str(&cfg.gas_price_oracle).context("Invalid GAS_PRICE_ORACLE")?;
    let gas_oracle = IGasPriceOracle::new(oracle_addr, &provider);
    let vault_addr = Address::from_str(&cfg.balancer_vault).context("Invalid BALANCER_VAULT")?;
    let vault = IBalancerVaultFee::new(vault_addr, &provider);
    let chainlink_addr = cfg
        .chainlink_eth_usd
        .as_deref()
        .and_then(|s| Address::from_str(s).ok());

    let mut count_complete = 0_usize;
    let mut count_estimated = 0_usize;
    let mut count_incomplete = 0_usize;

    for cand in &candidates {
        let bid = BlockId::number(cand.block_number);

        let (base_fee_wei, block_ts) = match provider
            .get_block_by_number(
                BlockNumberOrTag::Number(cand.block_number),
                BlockTransactionsKind::Hashes,
            )
            .await
        {
            Ok(Some(blk)) => (
                blk.header.base_fee_per_gas.map(|v| v as u128),
                Some(blk.header.timestamp),
            ),
            _ => (None, None),
        };

        let hist_oracle = match (chainlink_addr, block_ts) {
            (Some(feed_addr), Some(ts)) => {
                let feed = IAggregatorV3::new(feed_addr, &provider);
                match (
                    feed.decimals().block(bid).call().await,
                    feed.latestRoundData().block(bid).call().await,
                ) {
                    (Ok(dec_ret), Ok(rnd)) => {
                        let round_id: u128 = rnd.roundId.try_into().unwrap_or(0);
                        let answer: i128 = rnd.answer.try_into().unwrap_or(0);
                        let updated_at: u64 = rnd.updatedAt.try_into().unwrap_or(0);
                        validate_historical_oracle_round(
                            round_id,
                            answer,
                            dec_ret._0,
                            updated_at,
                            ts,
                            cfg.usd_inr_rate,
                        )
                    }
                    _ => None,
                }
            }
            _ => None,
        };

        let hist_flash_fee_pct = match vault.getProtocolFeesCollector().block(bid).call().await {
            Ok(col) => {
                let pfc = IProtocolFeesCollector::new(col._0, &provider);
                match pfc.getFlashLoanFeePercentage().block(bid).call().await {
                    Ok(fee_ret) => Some(fee_ret._0),
                    Err(_) => None,
                }
            }
            Err(_) => None,
        };

        // Reconstruct exact simulator calldata (including deterministic _minOnChainProfit)
        let calldata_opt = match (hist_oracle.as_ref(), hist_flash_fee_pct) {
            (Some(ora), Some(fee_pct)) => reconstruct_arbitrage_calldata(
                cand,
                fee_pct,
                cfg.min_net_profit_inr,
                ora.eth_inr_rate,
            )
            .ok(),
            _ => None,
        };

        let l1_fee_wei = match &calldata_opt {
            Some(cd) => match gas_oracle.getL1Fee(cd.clone()).block(bid).call().await {
                Ok(res) => res._0.try_into().ok(),
                Err(_) => None,
            },
            None => None,
        };

        let row = build_replay_row(
            cand,
            calldata_opt.as_ref().map(|b| b.len()),
            calldata_opt
                .as_ref()
                .map(|b| b.iter().filter(|&&x| x != 0).count()),
            base_fee_wei,
            None, // unbroadcast candidate -> priority fee Unknown
            None, // unbroadcast candidate -> L2 gas Estimated (350k)
            l1_fee_wei,
            hist_oracle.as_ref(),
            hist_flash_fee_pct,
            cfg.min_net_profit_inr,
        );

        match row.completeness {
            ReplayCompleteness::HistoricallyComplete => count_complete += 1,
            ReplayCompleteness::Estimated => count_estimated += 1,
            ReplayCompleteness::Incomplete => count_incomplete += 1,
        }

        let fmt_inr = |v: Option<f64>| match v {
            Some(x) => format!("INR {x:.4}"),
            None => "UNKNOWN".to_string(),
        };
        let oracle_meta = match &row.oracle_reading {
            Some(o) => format!(
                "eth_usd={:.2} ({:?}, round_id={} answer={} dec={} updated_at={} block_ts={}) usd_inr={:.2} ({:?}) eth_inr={:.2} ({:?})",
                o.eth_usd,
                row.eth_usd_provenance,
                o.round_id,
                o.answer,
                o.decimals,
                o.updated_at,
                o.block_timestamp,
                o.usd_inr_configured,
                row.usd_inr_provenance,
                o.eth_inr_rate,
                row.inr_conversion_provenance,
            ),
            None => format!(
                "eth_usd=UNKNOWN ({:?}) usd_inr={:.2} ({:?}) eth_inr=UNKNOWN ({:?})",
                row.eth_usd_provenance,
                cfg.usd_inr_rate,
                row.usd_inr_provenance,
                row.inr_conversion_provenance,
            ),
        };
        println!(
            "block={} symbol={} dir={} calldata_len={:?} nonzero_bytes={:?} ({:?}) gross={} dex_fees={} flash_fee={} ({:?}) l2_gas={} ({:?}, priority={:?}) l1_fee={} ({:?}) {} tax={} net={} completeness={} estimate_notes={:?} missing={:?}",
            row.block_number,
            row.symbol,
            row.direction_label,
            row.calldata_len,
            row.calldata_nonzero_bytes,
            row.calldata_provenance,
            fmt_inr(row.gross_inr),
            row.dex_fees_inr,
            fmt_inr(row.flash_loan_fee_inr),
            row.flash_fee_provenance,
            fmt_inr(row.l2_gas_inr),
            row.l2_gas_provenance,
            row.priority_fee_provenance,
            fmt_inr(row.l1_data_fee_inr),
            row.l1_fee_provenance,
            oracle_meta,
            fmt_inr(row.tax_inr),
            fmt_inr(row.net_inr),
            row.completeness.as_str(),
            row.estimate_notes,
            row.missing_fields,
        );
    }

    println!(
        "REPLAY_SUMMARY total={} historically_complete={} estimated={} incomplete={}",
        candidates.len(),
        count_complete,
        count_estimated,
        count_incomplete
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::types::DexKind;

    fn sample_cand(with_route: bool) -> ParsedCandidate {
        ParsedCandidate {
            block_number: 73258544,
            symbol: "CFG_6".to_string(),
            direction_label: "V3->AeroCL".to_string(),
            base_token: with_route.then(|| Address::repeat_byte(0x01)),
            quote_token: with_route.then(|| Address::repeat_byte(0x02)),
            leg1: with_route.then(|| SwapLegSpec {
                kind: DexKind::UniswapV3,
                router: Address::repeat_byte(0x03),
                factory: Address::ZERO,
                fee_or_tick_spacing: 500,
                stable: false,
            }),
            leg2: with_route.then(|| SwapLegSpec {
                kind: DexKind::AerodromeCL,
                router: Address::repeat_byte(0x04),
                factory: Address::ZERO,
                fee_or_tick_spacing: 1,
                stable: false,
            }),
            loan_wei: 10_000_000_000_000_000,
            expected_final_wei: 10_000_994_661_391_427,
            gross_wei: 994_661_391_427,
        }
    }

    #[test]
    fn test_calldata_reconstruction_matches_production_builder_and_rejects_invalid_i24() {
        use alloy::sol_types::SolCall;
        use shared::calldata::{compute_min_onchain_profit, try_to_sol_leg, IFlashArbExecutor};

        let with_route = sample_cand(true);
        let eth_inr = 127_500.0;
        let min_net_inr = 1.0;
        let cd =
            reconstruct_arbitrage_calldata(&with_route, U256::ZERO, min_net_inr, eth_inr).unwrap();

        // Build identical calldata using the production transaction builder pattern
        let provider = ProviderBuilder::new().on_http("http://127.0.0.1:8545".parse().unwrap());
        let executor = IFlashArbExecutor::new(Address::repeat_byte(0xAA), &provider);
        let min_profit =
            compute_min_onchain_profit(with_route.loan_wei, 0, min_net_inr, eth_inr).unwrap();
        let prod_call = executor.executeArbitrageMulti(
            with_route.base_token.unwrap(),
            U256::from(with_route.loan_wei),
            try_to_sol_leg(with_route.leg1.unwrap()).unwrap(),
            try_to_sol_leg(with_route.leg2.unwrap()).unwrap(),
            with_route.quote_token.unwrap(),
            min_profit,
        );
        let prod_bytes = prod_call.calldata();

        assert_eq!(
            cd.as_ref(),
            prod_bytes.as_ref(),
            "Replay calldata must match production builder byte-for-byte"
        );
        assert_eq!(cd.len(), 452);
        assert_eq!(
            &cd[..4],
            &IFlashArbExecutor::executeArbitrageMultiCall::SELECTOR
        );
        let nonzero = cd.iter().filter(|&&b| b != 0).count();
        assert!(
            nonzero > 60,
            "expected realistic nonzero-byte distribution, got {nonzero}"
        );

        // Out-of-range int24 must fail explicitly instead of coercing to 0
        let mut invalid_i24 = with_route.clone();
        invalid_i24.leg1.as_mut().unwrap().fee_or_tick_spacing = 8_388_608;
        assert!(
            reconstruct_arbitrage_calldata(&invalid_i24, U256::ZERO, min_net_inr, eth_inr).is_err()
        );

        let without_route = sample_cand(false);
        assert!(
            reconstruct_arbitrage_calldata(&without_route, U256::ZERO, min_net_inr, eth_inr)
                .is_err()
        );
    }

    #[test]
    fn test_historical_oracle_round_selection_and_staleness() {
        // Fresh round -> valid rate, with explicit ETH/USD vs configured USD/INR separation
        let ok = validate_historical_oracle_round(
            100,
            1500_00_000_000,
            8,
            1_700_000_000,
            1_700_000_500,
            85.0,
        );
        assert!(ok.is_some());
        let ok_r = ok.unwrap();
        assert!((ok_r.eth_usd - 1500.0).abs() < 1e-6);
        assert!((ok_r.usd_inr_configured - 85.0).abs() < 1e-6);
        assert!((ok_r.eth_inr_rate - 127_500.0).abs() < 1e-6);
        assert_eq!(ok_r.block_timestamp, 1_700_000_500);

        // Stale round (> 3600s) -> rejected
        let stale = validate_historical_oracle_round(
            100,
            1500_00_000_000,
            8,
            1_700_000_000,
            1_700_004_000,
            85.0,
        );
        assert!(stale.is_none());

        // Zero/negative answer or round_id == 0 -> rejected
        assert!(validate_historical_oracle_round(
            0,
            1500_00_000_000,
            8,
            1_700_000_000,
            1_700_000_100,
            85.0
        )
        .is_none());
        assert!(
            validate_historical_oracle_round(100, 0, 8, 1_700_000_000, 1_700_000_100, 85.0)
                .is_none()
        );
    }

    #[test]
    fn test_completeness_classifications_and_cost_model() {
        let cand = sample_cand(true);
        let oracle = HistoricalOracleReading {
            round_id: 1,
            answer: 1500_00_000_000,
            decimals: 8,
            updated_at: 100,
            block_timestamp: 200,
            eth_usd: 1500.0,
            usd_inr_configured: 85.0,
            eth_inr_rate: 127_500.0,
        };
        let cd =
            reconstruct_arbitrage_calldata(&cand, U256::ZERO, 1.0, oracle.eth_inr_rate).unwrap();
        let cd_len = cd.len();
        let cd_nz = cd.iter().filter(|&&b| b != 0).count();

        // 1. Unbroadcast candidate (no observed gas/priority) -> Estimated (NOT HistoricallyComplete)
        let est = build_replay_row(
            &cand,
            Some(cd_len),
            Some(cd_nz),
            Some(5_000_000),
            None,
            None,
            Some(100_000_000_000),
            Some(&oracle),
            Some(U256::ZERO),
            1.0,
        );
        assert_eq!(est.completeness, ReplayCompleteness::Estimated);
        assert_eq!(est.l2_gas_provenance, InputProvenance::Estimated);
        assert_eq!(est.priority_fee_provenance, InputProvenance::Unknown);
        assert_eq!(
            est.eth_usd_provenance,
            InputProvenance::HistoricallyObserved
        );
        assert_eq!(
            est.usd_inr_provenance,
            InputProvenance::ConfiguredAssumption
        );
        assert_eq!(
            est.inr_conversion_provenance,
            InputProvenance::PartiallyHistorical
        );
        assert!(est
            .estimate_notes
            .contains(&"priority_fee=unknown_omitted_0_optimistic"));

        // 2. Observed receipt gas + priority fee -> HistoricallyComplete
        let complete = build_replay_row(
            &cand,
            Some(cd_len),
            Some(cd_nz),
            Some(5_000_000),
            Some(1_000_000),
            Some(280_000),
            Some(100_000_000_000),
            Some(&oracle),
            Some(U256::from(10_000_000_000_000_u128)), // 0.1 bps fractional fee
            1.0,
        );
        assert_eq!(
            complete.completeness,
            ReplayCompleteness::HistoricallyComplete
        );
        assert!(complete.flash_loan_fee_inr.unwrap() > 0.0);

        // 3. Missing historical oracle or flash fee -> Incomplete (never silent zero)
        let inc = build_replay_row(
            &cand,
            Some(cd_len),
            Some(cd_nz),
            Some(5_000_000),
            None,
            None,
            Some(100_000_000_000),
            None,
            None,
            1.0,
        );
        assert_eq!(inc.completeness, ReplayCompleteness::Incomplete);
        assert_eq!(inc.net_inr, None);
        assert!(inc.missing_fields.contains(&"historical_eth_usd_oracle"));
        assert!(inc.missing_fields.contains(&"historical_flash_fee"));
    }

    #[test]
    fn test_parse_json_candidate_records() {
        let line = r#"2026-12-21T09:00:00Z INFO cryp_arb_bot: FILTERED_CANDIDATE_JSON={"block_number":73258544,"symbol":"CFG_6","direction_label":"V3->AeroCL","base_token":"0x0101010101010101010101010101010101010101","quote_token":"0x0202020202020202020202020202020202020202","leg1":{"kind":"UniswapV3","router":"0x0303030303030303030303030303030303030303","factory":"0x0000000000000000000000000000000000000000","fee_or_tick_spacing":500,"stable":false},"leg2":{"kind":"AerodromeCL","router":"0x0404040404040404040404040404040404040404","factory":"0x0000000000000000000000000000000000000000","fee_or_tick_spacing":1,"stable":false},"loan_wei":10000000000000000,"expected_final_wei":10000994661391427,"reason":"BELOW_LOWER_BOUND_FLOOR","gross_wei":994661391427,"min_cost_floor_wei":4944961240310,"ratio_bps":2011,"prefilter_us":0}"#;
        let parsed = parse_candidates_from_log(line);
        assert_eq!(parsed.len(), 1);
        assert!(reconstruct_arbitrage_calldata(&parsed[0], U256::ZERO, 1.0, 127_500.0).is_ok());
    }
}
