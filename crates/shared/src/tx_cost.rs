use alloy::eips::BlockId;
use alloy::primitives::{Address, Bytes, B256};
use alloy::providers::Provider;
use alloy::sol;
use alloy::transports::Transport;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const BASE_GAS_PRICE_ORACLE_ADDRESS: &str = "0x420000000000000000000000000000000000000F";

sol! {
    #[sol(rpc)]
    interface IGasPriceOracleCost {
        function getL1Fee(bytes memory _data) external view returns (uint256);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CostSource {
    ActualReceipt,
    ActualBlockAndReceipt,
    EstimatedGasPriceOracle,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReconstructedAmount {
    Actual { wei: u128, source: CostSource },
    Estimated { wei: u128, source: CostSource },
    Unknown { reason: String },
}

impl ReconstructedAmount {
    pub fn actual_wei(&self) -> Option<u128> {
        match self {
            ReconstructedAmount::Actual { wei, .. } => Some(*wei),
            _ => None,
        }
    }

    pub fn estimated_wei(&self) -> Option<u128> {
        match self {
            ReconstructedAmount::Estimated { wei, .. } => Some(*wei),
            _ => None,
        }
    }

    pub fn known_wei(&self) -> Option<u128> {
        match self {
            ReconstructedAmount::Actual { wei, .. }
            | ReconstructedAmount::Estimated { wei, .. } => Some(*wei),
            ReconstructedAmount::Unknown { .. } => None,
        }
    }

    pub fn is_actual(&self) -> bool {
        matches!(self, ReconstructedAmount::Actual { .. })
    }

    pub fn is_unknown(&self) -> bool {
        matches!(self, ReconstructedAmount::Unknown { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CostCompleteness {
    ActualComplete,
    EstimateAssisted { notes: Vec<String> },
    Incomplete { missing: Vec<String> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawReceiptCostFields {
    pub block_number: Option<u64>,
    pub tx_index: Option<u64>,
    pub status: Option<bool>,
    pub gas_used: Option<u128>,
    pub effective_gas_price_wei: Option<u128>,
    pub l1_fee_wei: Option<u128>,
    pub l1_gas_used: Option<u128>,
    pub l1_gas_price_wei: Option<u128>,
    pub l1_fee_scalar: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransactionCostBreakdown {
    pub chain_id: u64,
    pub tx_hash: B256,
    pub block_number: Option<u64>,
    pub tx_index: Option<u64>,
    pub status: Option<bool>,
    pub gas_used: Option<u128>,
    pub effective_gas_price_wei: Option<u128>,
    pub base_fee_per_gas_wei: Option<u128>,
    pub receipt_l1_gas_used: Option<u128>,
    pub receipt_l1_gas_price_wei: Option<u128>,
    pub receipt_l1_fee_scalar: Option<String>,
    pub l2_execution_fee: ReconstructedAmount,
    pub l2_base_fee: ReconstructedAmount,
    pub priority_fee_per_gas: ReconstructedAmount,
    pub priority_fee_total: ReconstructedAmount,
    pub l1_data_fee: ReconstructedAmount,
    pub total_actual_only_wei: Option<u128>,
    pub total_with_estimates_wei: Option<u128>,
    pub completeness: CostCompleteness,
}

impl TransactionCostBreakdown {
    /// Returns net profit in wei ONLY when all cost components are reconstructed from actual
    /// receipt and block data (`CostCompleteness::ActualComplete`).
    pub fn net_profit_actual_wei(&self, gross_profit_wei: i128) -> Option<i128> {
        if !matches!(self.completeness, CostCompleteness::ActualComplete) {
            return None;
        }
        let cost = i128::try_from(self.total_actual_only_wei?).ok()?;
        gross_profit_wei.checked_sub(cost)
    }

    /// Returns net profit in wei when all cost components are either actual or explicitly estimated.
    /// Returns `None` if any required cost component is `Unknown`.
    pub fn net_profit_with_estimates_wei(&self, gross_profit_wei: i128) -> Option<i128> {
        if matches!(self.completeness, CostCompleteness::Incomplete { .. }) {
            return None;
        }
        let cost = i128::try_from(self.total_with_estimates_wei?).ok()?;
        gross_profit_wei.checked_sub(cost)
    }
}

pub fn parse_hex_u128(val: Option<&Value>) -> Option<u128> {
    let s = val?.as_str()?.trim();
    let hex = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).unwrap_or(s);
    if hex.is_empty() {
        return None;
    }
    u128::from_str_radix(hex, 16).ok()
}

pub fn parse_hex_u64(val: Option<&Value>) -> Option<u64> {
    let s = val?.as_str()?.trim();
    let hex = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).unwrap_or(s);
    if hex.is_empty() {
        return None;
    }
    u64::from_str_radix(hex, 16).ok()
}

pub fn parse_receipt_cost_fields(receipt_json: &Value) -> RawReceiptCostFields {
    let status = parse_hex_u64(receipt_json.get("status")).map(|s| s == 1);
    let l1_fee_scalar = receipt_json
        .get("l1FeeScalar")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    RawReceiptCostFields {
        block_number: parse_hex_u64(receipt_json.get("blockNumber")),
        tx_index: parse_hex_u64(receipt_json.get("transactionIndex")),
        status,
        gas_used: parse_hex_u128(receipt_json.get("gasUsed")),
        effective_gas_price_wei: parse_hex_u128(receipt_json.get("effectiveGasPrice")),
        l1_fee_wei: parse_hex_u128(receipt_json.get("l1Fee")),
        l1_gas_used: parse_hex_u128(receipt_json.get("l1GasUsed")),
        l1_gas_price_wei: parse_hex_u128(receipt_json.get("l1GasPrice")),
        l1_fee_scalar,
    }
}

pub fn reconstruct_tx_cost_from_parts(
    chain_id: u64,
    tx_hash: B256,
    receipt: &RawReceiptCostFields,
    base_fee_per_gas_wei: Option<u128>,
    oracle_l1_fee_estimate_wei: Option<u128>,
    oracle_error: Option<&str>,
) -> TransactionCostBreakdown {
    let mut missing = Vec::new();
    let mut estimate_notes = Vec::new();

    let l2_execution_fee = match (receipt.gas_used, receipt.effective_gas_price_wei) {
        (Some(0), _) => {
            missing.push("gas_used (reported 0)".to_string());
            ReconstructedAmount::Unknown {
                reason: "receipt gasUsed is 0".to_string(),
            }
        }
        (None, _) => {
            missing.push("gas_used".to_string());
            ReconstructedAmount::Unknown {
                reason: "receipt missing gasUsed".to_string(),
            }
        }
        (_, None) => {
            missing.push("effective_gas_price_wei".to_string());
            ReconstructedAmount::Unknown {
                reason: "receipt missing effectiveGasPrice".to_string(),
            }
        }
        (Some(g), Some(eff)) => match g.checked_mul(eff) {
            Some(wei) => ReconstructedAmount::Actual {
                wei,
                source: CostSource::ActualReceipt,
            },
            None => {
                missing.push("l2_execution_fee (u128 overflow)".to_string());
                ReconstructedAmount::Unknown {
                    reason: "gas_used * effective_gas_price_wei overflowed u128".to_string(),
                }
            }
        },
    };

    let l2_base_fee = match (receipt.gas_used, base_fee_per_gas_wei) {
        (Some(g), Some(bf)) if g > 0 => match g.checked_mul(bf) {
            Some(wei) => ReconstructedAmount::Actual {
                wei,
                source: CostSource::ActualBlockAndReceipt,
            },
            None => ReconstructedAmount::Unknown {
                reason: "gas_used * base_fee_per_gas_wei overflowed u128".to_string(),
            },
        },
        _ => ReconstructedAmount::Unknown {
            reason: "gas_used or block baseFeePerGas unavailable".to_string(),
        },
    };

    let priority_fee_per_gas = match (receipt.effective_gas_price_wei, base_fee_per_gas_wei) {
        (Some(eff), Some(bf)) if eff >= bf => ReconstructedAmount::Actual {
            wei: eff - bf,
            source: CostSource::ActualBlockAndReceipt,
        },
        (Some(eff), Some(bf)) => {
            missing.push("priority_fee_per_gas (effective < base_fee)".to_string());
            ReconstructedAmount::Unknown {
                reason: format!("effectiveGasPrice ({eff}) < baseFeePerGas ({bf})"),
            }
        }
        (None, _) => {
            missing.push("priority_fee_per_gas (missing effectiveGasPrice)".to_string());
            ReconstructedAmount::Unknown {
                reason: "receipt missing effectiveGasPrice".to_string(),
            }
        }
        (_, None) => {
            missing.push("priority_fee_per_gas (missing baseFeePerGas)".to_string());
            ReconstructedAmount::Unknown {
                reason: "block header missing baseFeePerGas".to_string(),
            }
        }
    };

    let priority_fee_total = match (receipt.gas_used, priority_fee_per_gas.actual_wei()) {
        (Some(g), Some(tip)) if g > 0 => match g.checked_mul(tip) {
            Some(wei) => ReconstructedAmount::Actual {
                wei,
                source: CostSource::ActualBlockAndReceipt,
            },
            None => ReconstructedAmount::Unknown {
                reason: "gas_used * priority_fee_per_gas overflowed u128".to_string(),
            },
        },
        _ => ReconstructedAmount::Unknown {
            reason: "gas_used or priority_fee_per_gas unavailable".to_string(),
        },
    };

    // Strict provenance: receipt l1Fee is authoritative Actual; never overwrite with oracle estimate.
    let l1_data_fee = if let Some(actual_l1) = receipt.l1_fee_wei {
        ReconstructedAmount::Actual {
            wei: actual_l1,
            source: CostSource::ActualReceipt,
        }
    } else if let Some(est_l1) = oracle_l1_fee_estimate_wei {
        estimate_notes.push("l1_data_fee estimated via GasPriceOracle.getL1Fee".to_string());
        ReconstructedAmount::Estimated {
            wei: est_l1,
            source: CostSource::EstimatedGasPriceOracle,
        }
    } else {
        let reason = match oracle_error {
            Some(err) => format!("receipt l1Fee absent and oracle fallback failed: {err}"),
            None => "receipt l1Fee absent and no oracle estimate available".to_string(),
        };
        missing.push("l1_data_fee".to_string());
        ReconstructedAmount::Unknown { reason }
    };

    let total_actual_only_wei = if missing.is_empty() && estimate_notes.is_empty() {
        match (l2_execution_fee.actual_wei(), l1_data_fee.actual_wei()) {
            (Some(l2), Some(l1)) => l2.checked_add(l1),
            _ => None,
        }
    } else {
        None
    };

    let total_with_estimates_wei = if missing.is_empty() {
        match (l2_execution_fee.known_wei(), l1_data_fee.known_wei()) {
            (Some(l2), Some(l1)) => l2.checked_add(l1),
            _ => None,
        }
    } else {
        None
    };

    let completeness = if !missing.is_empty() {
        CostCompleteness::Incomplete { missing }
    } else if !estimate_notes.is_empty() {
        CostCompleteness::EstimateAssisted {
            notes: estimate_notes,
        }
    } else {
        CostCompleteness::ActualComplete
    };

    TransactionCostBreakdown {
        chain_id,
        tx_hash,
        block_number: receipt.block_number,
        tx_index: receipt.tx_index,
        status: receipt.status,
        gas_used: receipt.gas_used,
        effective_gas_price_wei: receipt.effective_gas_price_wei,
        base_fee_per_gas_wei,
        receipt_l1_gas_used: receipt.l1_gas_used,
        receipt_l1_gas_price_wei: receipt.l1_gas_price_wei,
        receipt_l1_fee_scalar: receipt.l1_fee_scalar.clone(),
        l2_execution_fee,
        l2_base_fee,
        priority_fee_per_gas,
        priority_fee_total,
        l1_data_fee,
        total_actual_only_wei,
        total_with_estimates_wei,
        completeness,
    }
}

/// Reconstructs transaction costs from actual receipt and block data via read-only RPC calls.
/// Only invokes `GasPriceOracle.getL1Fee` if the receipt lacks `l1Fee`.
pub async fn reconstruct_tx_cost_from_rpc<P, T>(
    provider: &P,
    chain_id: u64,
    tx_hash: B256,
    gas_price_oracle: Option<Address>,
) -> Result<TransactionCostBreakdown>
where
    P: Provider<T>,
    T: Transport + Clone,
{
    let receipt_val: Value = provider
        .raw_request("eth_getTransactionReceipt".into(), [tx_hash])
        .await
        .with_context(|| format!("eth_getTransactionReceipt failed for {tx_hash:?}"))?;

    if receipt_val.is_null() {
        bail!("Transaction receipt not found for {tx_hash:?}");
    }

    let receipt = parse_receipt_cost_fields(&receipt_val);
    let block_number = receipt
        .block_number
        .with_context(|| format!("Receipt for {tx_hash:?} missing blockNumber"))?;

    let block = provider
        .get_block_by_number(block_number.into(), false.into())
        .await
        .with_context(|| format!("Failed to fetch block {block_number}"))?
        .with_context(|| format!("Block {block_number} not found"))?;
    let base_fee_per_gas_wei = block.header.base_fee_per_gas.map(|bf| bf as u128);

    let mut oracle_l1_fee_estimate_wei = None;
    let mut oracle_error: Option<String> = None;

    if receipt.l1_fee_wei.is_none() {
        if let Some(oracle_addr) = gas_price_oracle {
            let tx_val: Result<Value> = provider
                .raw_request("eth_getTransactionByHash".into(), [tx_hash])
                .await
                .map_err(Into::into);
            match tx_val {
                Ok(v) if !v.is_null() => {
                    if let Some(input_hex) = v.get("input").and_then(|x| x.as_str()) {
                        match input_hex.parse::<Bytes>() {
                            Ok(input_bytes) => {
                                let oracle = IGasPriceOracleCost::new(oracle_addr, provider);
                                match oracle
                                    .getL1Fee(input_bytes)
                                    .block(BlockId::number(block_number))
                                    .call()
                                    .await
                                {
                                    Ok(res) => match u128::try_from(res._0) {
                                        Ok(val) => oracle_l1_fee_estimate_wei = Some(val),
                                        Err(_) => {
                                            oracle_error =
                                                Some("getL1Fee result overflowed u128".to_string())
                                        }
                                    },
                                    Err(e) => {
                                        oracle_error = Some(format!("getL1Fee call failed: {e}"))
                                    }
                                }
                            }
                            Err(e) => {
                                oracle_error = Some(format!("Invalid tx input hex: {e}"));
                            }
                        }
                    } else {
                        oracle_error = Some("eth_getTransactionByHash missing input".to_string());
                    }
                }
                Ok(_) => {
                    oracle_error = Some("eth_getTransactionByHash returned null".to_string());
                }
                Err(e) => {
                    oracle_error = Some(format!("eth_getTransactionByHash failed: {e}"));
                }
            }
        }
    }

    Ok(reconstruct_tx_cost_from_parts(
        chain_id,
        tx_hash,
        &receipt,
        base_fee_per_gas_wei,
        oracle_l1_fee_estimate_wei,
        oracle_error.as_deref(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_reconstruct_actual_complete_base_receipt() {
        let receipt_json = json!({
            "blockNumber": "0x4712000",
            "transactionIndex": "0x3",
            "status": "0x1",
            "gasUsed": "0x186a0",              // 100,000
            "effectiveGasPrice": "0x989680",   // 10,000,000 wei (0.01 gwei)
            "l1Fee": "0x5f5e100",              // 100,000,000 wei
            "l1GasUsed": "0x640",              // 1,600
            "l1GasPrice": "0x3b9aca00",        // 1 gwei
            "l1FeeScalar": "0.684"
        });
        let receipt = parse_receipt_cost_fields(&receipt_json);
        let base_fee = Some(4_000_000_u128); // 0.004 gwei

        // Even if an oracle estimate is passed, actual receipt l1Fee must win and stay Actual.
        let breakdown = reconstruct_tx_cost_from_parts(
            8453,
            B256::repeat_byte(0x11),
            &receipt,
            base_fee,
            Some(999_999_999),
            None,
        );

        assert_eq!(breakdown.completeness, CostCompleteness::ActualComplete);
        assert_eq!(
            breakdown.l2_execution_fee,
            ReconstructedAmount::Actual {
                wei: 1_000_000_000_000,
                source: CostSource::ActualReceipt,
            }
        );
        assert_eq!(
            breakdown.priority_fee_per_gas,
            ReconstructedAmount::Actual {
                wei: 6_000_000,
                source: CostSource::ActualBlockAndReceipt,
            }
        );
        assert_eq!(
            breakdown.priority_fee_total,
            ReconstructedAmount::Actual {
                wei: 600_000_000_000,
                source: CostSource::ActualBlockAndReceipt,
            }
        );
        assert_eq!(
            breakdown.l1_data_fee,
            ReconstructedAmount::Actual {
                wei: 100_000_000,
                source: CostSource::ActualReceipt,
            }
        );
        assert_eq!(breakdown.total_actual_only_wei, Some(1_000_100_000_000));
        assert_eq!(breakdown.total_with_estimates_wei, Some(1_000_100_000_000));
        assert_eq!(
            breakdown.net_profit_actual_wei(2_000_000_000_000),
            Some(999_900_000_000)
        );
    }

    #[test]
    fn test_reconstruct_estimate_assisted_keeps_actual_and_estimated_distinct() {
        let receipt_json = json!({
            "blockNumber": "0x10",
            "transactionIndex": "0x0",
            "status": "0x1",
            "gasUsed": "0xc350",            // 50,000
            "effectiveGasPrice": "0x3e8"    // 1,000 wei
        });
        let receipt = parse_receipt_cost_fields(&receipt_json);
        let breakdown = reconstruct_tx_cost_from_parts(
            8453,
            B256::repeat_byte(0x22),
            &receipt,
            Some(400),
            Some(25_000_000),
            None,
        );

        assert!(matches!(
            breakdown.completeness,
            CostCompleteness::EstimateAssisted { .. }
        ));
        assert!(breakdown.l2_execution_fee.is_actual());
        assert_eq!(
            breakdown.l1_data_fee,
            ReconstructedAmount::Estimated {
                wei: 25_000_000,
                source: CostSource::EstimatedGasPriceOracle,
            }
        );
        assert_eq!(breakdown.total_actual_only_wei, None);
        assert_eq!(breakdown.total_with_estimates_wei, Some(75_000_000));
        assert_eq!(breakdown.net_profit_actual_wei(100_000_000), None);
        assert_eq!(
            breakdown.net_profit_with_estimates_wei(100_000_000),
            Some(25_000_000)
        );
    }

    #[test]
    fn test_missing_cost_data_remains_unknown_and_never_becomes_zero() {
        let receipt_json = json!({
            "blockNumber": "0x10",
            "transactionIndex": "0x1",
            "status": "0x0",
            "gasUsed": "0x5208",            // 21,000
            "effectiveGasPrice": "0x3e8"    // 1,000 wei
        });
        let receipt = parse_receipt_cost_fields(&receipt_json);
        // Missing base_fee_per_gas AND missing l1Fee (and oracle failed)
        let breakdown = reconstruct_tx_cost_from_parts(
            8453,
            B256::repeat_byte(0x33),
            &receipt,
            None,
            None,
            Some("archive pruned"),
        );

        assert!(matches!(
            breakdown.completeness,
            CostCompleteness::Incomplete { .. }
        ));
        assert!(breakdown.priority_fee_per_gas.is_unknown());
        assert!(breakdown.l1_data_fee.is_unknown());
        assert_eq!(breakdown.total_actual_only_wei, None);
        assert_eq!(breakdown.total_with_estimates_wei, None);
        assert_eq!(breakdown.net_profit_actual_wei(1_000_000_000), None);
        assert_eq!(breakdown.net_profit_with_estimates_wei(1_000_000_000), None);
    }

    #[test]
    fn test_effective_below_base_fee_marks_priority_fee_unknown() {
        let receipt = RawReceiptCostFields {
            block_number: Some(100),
            tx_index: Some(0),
            status: Some(true),
            gas_used: Some(21_000),
            effective_gas_price_wei: Some(500),
            l1_fee_wei: Some(1_000),
            l1_gas_used: None,
            l1_gas_price_wei: None,
            l1_fee_scalar: None,
        };
        let breakdown = reconstruct_tx_cost_from_parts(
            8453,
            B256::repeat_byte(0x44),
            &receipt,
            Some(1_000),
            None,
            None,
        );
        assert!(breakdown.priority_fee_per_gas.is_unknown());
        assert!(matches!(
            breakdown.completeness,
            CostCompleteness::Incomplete { .. }
        ));
        assert_eq!(breakdown.total_actual_only_wei, None);
    }
}
