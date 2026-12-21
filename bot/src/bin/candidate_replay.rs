use alloy::eips::{BlockId, BlockNumberOrTag};
use alloy::primitives::{Address, Bytes};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::rpc::types::BlockTransactionsKind;
use alloy::sol;
use anyhow::{Context, Result};
use shared::config::SystemConfig;
use shared::tax::evaluate_inr_profitability;
use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::str::FromStr;

const REPLAY_L2_GAS_UNITS: u128 = 350_000;

sol! {
    #[sol(rpc)]
    interface IGasPriceOracle {
        function getL1Fee(bytes memory _data) external view returns (uint256);
    }

    #[sol(rpc)]
    interface IAggregatorV3 {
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
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedCandidate {
    block_number: u64,
    symbol: String,
    direction_label: String,
    loan_wei: u128,
    expected_final_wei: u128,
    gross_wei: u128,
}

#[derive(Debug, Clone, PartialEq)]
struct CandidateReplayRow {
    block_number: u64,
    symbol: String,
    direction_label: String,
    gross_inr: Option<f64>,
    dex_fees_inr: &'static str,
    flash_loan_fee_inr: Option<f64>,
    l2_gas_inr: Option<f64>,
    l1_data_fee_inr: Option<f64>,
    tax_inr: Option<f64>,
    net_inr: Option<f64>,
    data_completeness: &'static str,
    missing_fields: Vec<&'static str>,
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
    let mut cursor = 0_usize;
    let needle = "FilteredCandidateRecord {";
    while let Some(pos) = content[cursor..].find(needle) {
        let abs_start = cursor + pos + needle.len();
        let Some(end_rel) = content[abs_start..].find('}') else {
            break;
        };
        let chunk = &content[abs_start..abs_start + end_rel];
        cursor = abs_start + end_rel + 1;

        let Some(block_number) = extract_field(chunk, "block_number").and_then(|s| s.parse().ok()) else {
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

        if seen.insert((block_number, symbol.clone(), direction_label.clone(), loan_wei)) {
            out.push(ParsedCandidate {
                block_number,
                symbol,
                direction_label,
                loan_wei,
                expected_final_wei,
                gross_wei,
            });
        }
    }
    out
}

fn build_replay_row(
    cand: &ParsedCandidate,
    base_fee_wei: Option<u128>,
    l1_fee_wei: Option<u128>,
    eth_inr_rate: Option<f64>,
    flash_loan_fee_bps: u128,
    min_net_profit_inr: f64,
) -> CandidateReplayRow {
    let mut missing = Vec::new();
    if base_fee_wei.is_none() {
        missing.push("l2_base_fee");
    }
    if l1_fee_wei.is_none() {
        missing.push("l1_data_fee");
    }
    if eth_inr_rate.is_none() {
        missing.push("eth_inr_rate");
    }

    let Some(eth_inr) = eth_inr_rate else {
        return CandidateReplayRow {
            block_number: cand.block_number,
            symbol: cand.symbol.clone(),
            direction_label: cand.direction_label.clone(),
            gross_inr: None,
            dex_fees_inr: "included_in_quote",
            flash_loan_fee_inr: None,
            l2_gas_inr: None,
            l1_data_fee_inr: None,
            tax_inr: None,
            net_inr: None,
            data_completeness: "Incomplete",
            missing_fields: missing,
        };
    };

    let gross_inr = (cand.gross_wei as f64 / 1e18_f64) * eth_inr;
    let flash_wei = (cand.loan_wei * flash_loan_fee_bps) / 10_000;
    let flash_loan_fee_inr = (flash_wei as f64 / 1e18_f64) * eth_inr;
    let l2_gas_inr = base_fee_wei.map(|bf| ((REPLAY_L2_GAS_UNITS * bf) as f64 / 1e18_f64) * eth_inr);
    let l1_data_fee_inr = l1_fee_wei.map(|l1| (l1 as f64 / 1e18_f64) * eth_inr);

    match (base_fee_wei, l1_fee_wei) {
        (Some(bf), Some(l1)) => {
            let total_gas_wei = REPLAY_L2_GAS_UNITS.saturating_mul(bf).saturating_add(l1);
            let eval = evaluate_inr_profitability(
                cand.loan_wei,
                cand.expected_final_wei,
                flash_loan_fee_bps,
                true,
                0,
                total_gas_wei,
                eth_inr,
                min_net_profit_inr,
            );
            CandidateReplayRow {
                block_number: cand.block_number,
                symbol: cand.symbol.clone(),
                direction_label: cand.direction_label.clone(),
                gross_inr: Some(eval.gross_gain_inr),
                dex_fees_inr: "included_in_quote",
                flash_loan_fee_inr: Some(eval.flash_loan_fee_inr),
                l2_gas_inr,
                l1_data_fee_inr,
                tax_inr: Some(eval.tax_liability_inr),
                net_inr: Some(eval.true_net_profit_inr),
                data_completeness: "Complete",
                missing_fields: missing,
            }
        }
        _ => CandidateReplayRow {
            block_number: cand.block_number,
            symbol: cand.symbol.clone(),
            direction_label: cand.direction_label.clone(),
            gross_inr: Some(gross_inr),
            dex_fees_inr: "included_in_quote",
            flash_loan_fee_inr: Some(flash_loan_fee_inr),
            l2_gas_inr,
            l1_data_fee_inr,
            tax_inr: None,
            net_inr: None,
            data_completeness: "Incomplete",
            missing_fields: missing,
        },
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

    let raw_bytes = fs::read(&log_path)
        .with_context(|| format!("Failed to read log file: {log_path}"))?;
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
    println!("Parsed {} unique candidates from {}", candidates.len(), log_path);
    if candidates.is_empty() {
        return Ok(());
    }

    let cfg = SystemConfig::from_env()?;
    let url = cfg.rpc_url.parse().context("Invalid RPC_URL")?;
    let provider = ProviderBuilder::new().on_http(url);
    let oracle_addr = Address::from_str(&cfg.gas_price_oracle).context("Invalid GAS_PRICE_ORACLE")?;
    let oracle = IGasPriceOracle::new(oracle_addr, &provider);
    let sample_calldata = Bytes::from(vec![0_u8; 324]);

    let eth_inr_rate: Option<f64> = if let Some(feed_str) = &cfg.chainlink_eth_usd {
        if let Ok(feed_addr) = Address::from_str(feed_str) {
            let feed = IAggregatorV3::new(feed_addr, &provider);
            match feed.latestRoundData().call().await {
                Ok(r) => {
                    let raw: i128 = r.answer.try_into().unwrap_or(0);
                    if raw > 0 {
                        Some((raw as f64 / 1e8_f64) * cfg.usd_inr_rate)
                    } else {
                        None
                    }
                }
                Err(_) => None,
            }
        } else {
            None
        }
    } else {
        Some(cfg.eth_inr_rate)
    };

    for cand in &candidates {
        let base_fee_wei = match provider
            .get_block_by_number(
                BlockNumberOrTag::Number(cand.block_number),
                BlockTransactionsKind::Hashes,
            )
            .await
        {
            Ok(Some(blk)) => blk.header.base_fee_per_gas.map(|v| v as u128),
            _ => None,
        };
        let l1_fee_wei = match oracle
            .getL1Fee(sample_calldata.clone())
            .block(BlockId::number(cand.block_number))
            .call()
            .await
        {
            Ok(res) => res._0.try_into().ok(),
            Err(_) => None,
        };

        let row = build_replay_row(
            cand,
            base_fee_wei,
            l1_fee_wei,
            eth_inr_rate,
            cfg.flash_loan_fee_bps,
            cfg.min_net_profit_inr,
        );
        let fmt_opt = |v: Option<f64>| match v {
            Some(x) => format!("INR {x:.4}"),
            None => "UNKNOWN".to_string(),
        };
        println!(
            "block={} symbol={} dir={} gross={} dex_fees={} flash_fee={} l2_gas={} l1_fee={} tax={} net={} completeness={} missing={:?}",
            row.block_number,
            row.symbol,
            row.direction_label,
            fmt_opt(row.gross_inr),
            row.dex_fees_inr,
            fmt_opt(row.flash_loan_fee_inr),
            fmt_opt(row.l2_gas_inr),
            fmt_opt(row.l1_data_fee_inr),
            fmt_opt(row.tax_inr),
            fmt_opt(row.net_inr),
            row.data_completeness,
            row.missing_fields,
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_filtered_candidate_records_and_completeness() {
        let log = r#"
        FilteredCandidateRecord { block_number: 73258544, symbol: "CFG_6", direction_label: "V3->AeroCL", loan_wei: 10000000000000000, expected_final_wei: 10000994661391427, reason: "BELOW_LOWER_BOUND_FLOOR", gross_wei: 994661391427, min_cost_floor_wei: 4944961240310, ratio_bps: 2011, prefilter_us: 0 }
        "#;
        let parsed = parse_candidates_from_log(log);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].block_number, 73258544);
        assert_eq!(parsed[0].loan_wei, 10_000_000_000_000_000);

        let complete = build_replay_row(
            &parsed[0],
            Some(5_000_000),
            Some(100_000_000_000),
            Some(123_000.0),
            0,
            1.0,
        );
        assert_eq!(complete.data_completeness, "Complete");
        assert!(complete.net_inr.unwrap() < 0.0);

        // Missing L1 fee must remain UNKNOWN / Incomplete, never zero
        let incomplete = build_replay_row(&parsed[0], Some(5_000_000), None, Some(123_000.0), 0, 1.0);
        assert_eq!(incomplete.data_completeness, "Incomplete");
        assert_eq!(incomplete.l1_data_fee_inr, None);
        assert_eq!(incomplete.net_inr, None);
        assert_eq!(incomplete.missing_fields, vec!["l1_data_fee"]);
    }
}
