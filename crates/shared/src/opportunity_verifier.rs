use crate::pool_state::{PoolProtocol, PoolStateStore, UnavailableReason};
use crate::tax::POST_TAX_RETENTION;
use crate::tx_cost::{CostCompleteness, TransactionCostBreakdown};
use alloy::eips::BlockId;
use alloy::primitives::{
    aliases::{I24, U24},
    Address, U160, U256,
};
use alloy::providers::Provider;
use alloy::sol;
use alloy::transports::Transport;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

sol! {
    #[sol(rpc)]
    interface IV2RouterVerify {
        function getAmountsOut(uint256 amountIn, address[] calldata path) external view returns (uint256[] memory amounts);
    }

    #[sol(rpc)]
    interface IV3QuoterVerify {
        struct QuoteExactInputSingleParams {
            address tokenIn;
            address tokenOut;
            uint256 amountIn;
            uint24 fee;
            uint160 sqrtPriceLimitX96;
        }
        function quoteExactInputSingle(QuoteExactInputSingleParams memory params)
            external
            returns (uint256 amountOut, uint160 sqrtPriceX96After, uint32 initializedTicksCrossed, uint256 gasEstimate);
    }

    #[sol(rpc)]
    interface IAeroV2RouterVerify {
        struct Route {
            address from;
            address to;
            bool stable;
            address factory;
        }
        function getAmountsOut(uint256 amountIn, Route[] memory routes) external view returns (uint256[] memory amounts);
    }

    #[sol(rpc)]
    interface IAeroClQuoterVerify {
        struct QuoteExactInputSingleParams {
            address tokenIn;
            address tokenOut;
            uint256 amountIn;
            int24 tickSpacing;
            uint160 sqrtPriceLimitX96;
        }
        function quoteExactInputSingle(QuoteExactInputSingleParams memory params)
            external
            returns (uint256 amountOut, uint160 sqrtPriceX96After, uint32 initializedTicksCrossed, uint256 gasEstimate);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedSwapLeg {
    pub pool: Address,
    pub protocol: PoolProtocol,
    pub router_or_quoter: Address,
    pub factory: Address,
    pub fee_or_tick_spacing: i32,
    pub stable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpportunityCandidate {
    pub chain_id: u64,
    pub block_number: u64,
    pub symbol: String,
    pub borrow_token: Address,
    pub intermediate_token: Address,
    pub loan_amount_wei: u128,
    pub leg1: VerifiedSwapLeg,
    pub leg2: VerifiedSwapLeg,
    pub flash_loan_fee_bps: u128,
    pub quoted_leg1_out_wei: Option<u128>,
    pub quoted_leg2_out_wei: Option<u128>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationPolicy {
    pub max_signal_age_blocks: u64,
    pub min_net_profit_wei: u128,
    pub allow_estimate_assisted_costs: bool,
    pub min_priority_fee_per_gas_wei: Option<u128>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VerificationRejection {
    SelfArbitrageSamePool {
        pool: Address,
    },
    ZeroLoanAmount,
    StaleSignal {
        signal_block: u64,
        evaluation_block: u64,
        max_age_blocks: u64,
    },
    PoolStateUnavailable {
        pool: Address,
        reason: UnavailableReason,
    },
    QuoteVerificationFailed {
        leg: String,
        detail: String,
    },
    NoGrossSpreadAfterFlashFee {
        repayment_wei: u128,
        verified_leg2_out_wei: u128,
    },
    IncompleteCostEvidence {
        missing: Vec<String>,
    },
    EstimateAssistedCostsDisallowed {
        notes: Vec<String>,
    },
    PriorityFeeBelowMinimum {
        observed_wei: u128,
        min_required_wei: u128,
    },
    UnprofitableAfterTxCost {
        gross_profit_wei: u128,
        total_cost_wei: u128,
    },
    BelowMinNetProfit {
        post_tax_net_wei: u128,
        min_required_wei: u128,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VerificationVerdict {
    VerifiedProfitable,
    Rejected(VerificationRejection),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpportunityVerificationReport {
    pub chain_id: u64,
    pub signal_block: u64,
    pub evaluation_block: u64,
    pub symbol: String,
    pub loan_amount_wei: u128,
    pub verified_leg1_out_wei: Option<u128>,
    pub verified_leg2_out_wei: Option<u128>,
    pub quote_divergence_wei: Option<i128>,
    pub flash_fee_wei: u128,
    pub gross_profit_after_flash_wei: Option<u128>,
    pub cost_completeness: CostCompleteness,
    pub total_cost_wei: Option<u128>,
    pub cost_is_actual_only: bool,
    pub pre_tax_net_wei: Option<i128>,
    pub tax_reserve_wei: Option<u128>,
    pub post_tax_net_wei: Option<i128>,
    pub verdict: VerificationVerdict,
}

fn reject_report(
    candidate: &OpportunityCandidate,
    evaluation_block: u64,
    verified_leg1_out_wei: Option<u128>,
    verified_leg2_out_wei: Option<u128>,
    flash_fee_wei: u128,
    gross_profit_after_flash_wei: Option<u128>,
    cost: &TransactionCostBreakdown,
    rejection: VerificationRejection,
) -> OpportunityVerificationReport {
    let quote_divergence_wei = match (verified_leg2_out_wei, candidate.quoted_leg2_out_wei) {
        (Some(v), Some(q)) => i128::try_from(v)
            .ok()
            .zip(i128::try_from(q).ok())
            .map(|(vi, qi)| vi - qi),
        _ => None,
    };
    OpportunityVerificationReport {
        chain_id: candidate.chain_id,
        signal_block: candidate.block_number,
        evaluation_block,
        symbol: candidate.symbol.clone(),
        loan_amount_wei: candidate.loan_amount_wei,
        verified_leg1_out_wei,
        verified_leg2_out_wei,
        quote_divergence_wei,
        flash_fee_wei,
        gross_profit_after_flash_wei,
        cost_completeness: cost.completeness.clone(),
        total_cost_wei: None,
        cost_is_actual_only: matches!(cost.completeness, CostCompleteness::ActualComplete),
        pre_tax_net_wei: None,
        tax_reserve_wei: None,
        post_tax_net_wei: None,
        verdict: VerificationVerdict::Rejected(rejection),
    }
}

/// Independently verifies whether `candidate` was genuinely executable and net-profitable at
/// `candidate.block_number` given reconciled `pool_store` state, independently verified leg outputs,
/// and reconstructed transaction costs (`cost`).
pub fn verify_opportunity_with_evidence(
    candidate: &OpportunityCandidate,
    evaluation_block: u64,
    pool_store: &PoolStateStore,
    verified_leg1_out_wei: u128,
    verified_leg2_out_wei: u128,
    cost: &TransactionCostBreakdown,
    policy: &VerificationPolicy,
) -> OpportunityVerificationReport {
    let flash_fee_wei = if candidate.flash_loan_fee_bps == 0 {
        0
    } else {
        candidate
            .loan_amount_wei
            .saturating_mul(candidate.flash_loan_fee_bps)
            .div_ceil(10_000)
    };

    if candidate.loan_amount_wei == 0 {
        return reject_report(
            candidate,
            evaluation_block,
            Some(verified_leg1_out_wei),
            Some(verified_leg2_out_wei),
            flash_fee_wei,
            None,
            cost,
            VerificationRejection::ZeroLoanAmount,
        );
    }

    if candidate.leg1.pool == candidate.leg2.pool {
        return reject_report(
            candidate,
            evaluation_block,
            Some(verified_leg1_out_wei),
            Some(verified_leg2_out_wei),
            flash_fee_wei,
            None,
            cost,
            VerificationRejection::SelfArbitrageSamePool {
                pool: candidate.leg1.pool,
            },
        );
    }

    if evaluation_block > candidate.block_number.saturating_add(policy.max_signal_age_blocks) {
        return reject_report(
            candidate,
            evaluation_block,
            Some(verified_leg1_out_wei),
            Some(verified_leg2_out_wei),
            flash_fee_wei,
            None,
            cost,
            VerificationRejection::StaleSignal {
                signal_block: candidate.block_number,
                evaluation_block,
                max_age_blocks: policy.max_signal_age_blocks,
            },
        );
    }

    // Fail closed if either pool is uninitialized, stale, incomplete (e.g. incomplete CL tick map), or unavailable.
    for pool_addr in [candidate.leg1.pool, candidate.leg2.pool] {
        if let Err(reason) = pool_store.usable_pool_state(&pool_addr, candidate.block_number) {
            return reject_report(
                candidate,
                evaluation_block,
                Some(verified_leg1_out_wei),
                Some(verified_leg2_out_wei),
                flash_fee_wei,
                None,
                cost,
                VerificationRejection::PoolStateUnavailable {
                    pool: pool_addr,
                    reason,
                },
            );
        }
    }

    let repayment_wei = candidate.loan_amount_wei.saturating_add(flash_fee_wei);
    if verified_leg2_out_wei <= repayment_wei {
        return reject_report(
            candidate,
            evaluation_block,
            Some(verified_leg1_out_wei),
            Some(verified_leg2_out_wei),
            flash_fee_wei,
            Some(0),
            cost,
            VerificationRejection::NoGrossSpreadAfterFlashFee {
                repayment_wei,
                verified_leg2_out_wei,
            },
        );
    }
    let gross_profit_wei = verified_leg2_out_wei - repayment_wei;

    // Fail closed on incomplete cost evidence (never treat missing L1/L2/priority fee as zero).
    let (total_cost_wei, cost_is_actual_only) = match &cost.completeness {
        CostCompleteness::ActualComplete => match cost.total_actual_only_wei {
            Some(c) => (c, true),
            None => {
                return reject_report(
                    candidate,
                    evaluation_block,
                    Some(verified_leg1_out_wei),
                    Some(verified_leg2_out_wei),
                    flash_fee_wei,
                    Some(gross_profit_wei),
                    cost,
                    VerificationRejection::IncompleteCostEvidence {
                        missing: vec!["total_actual_only_wei".to_string()],
                    },
                );
            }
        },
        CostCompleteness::EstimateAssisted { notes } => {
            if !policy.allow_estimate_assisted_costs {
                return reject_report(
                    candidate,
                    evaluation_block,
                    Some(verified_leg1_out_wei),
                    Some(verified_leg2_out_wei),
                    flash_fee_wei,
                    Some(gross_profit_wei),
                    cost,
                    VerificationRejection::EstimateAssistedCostsDisallowed {
                        notes: notes.clone(),
                    },
                );
            }
            match cost.total_with_estimates_wei {
                Some(c) => (c, false),
                None => {
                    return reject_report(
                        candidate,
                        evaluation_block,
                        Some(verified_leg1_out_wei),
                        Some(verified_leg2_out_wei),
                        flash_fee_wei,
                        Some(gross_profit_wei),
                        cost,
                        VerificationRejection::IncompleteCostEvidence {
                            missing: vec!["total_with_estimates_wei".to_string()],
                        },
                    );
                }
            }
        }
        CostCompleteness::Incomplete { missing } => {
            return reject_report(
                candidate,
                evaluation_block,
                Some(verified_leg1_out_wei),
                Some(verified_leg2_out_wei),
                flash_fee_wei,
                Some(gross_profit_wei),
                cost,
                VerificationRejection::IncompleteCostEvidence {
                    missing: missing.clone(),
                },
            );
        }
    };

    if let Some(min_tip) = policy.min_priority_fee_per_gas_wei {
        match cost.priority_fee_per_gas.known_wei() {
            Some(obs) if obs < min_tip => {
                return reject_report(
                    candidate,
                    evaluation_block,
                    Some(verified_leg1_out_wei),
                    Some(verified_leg2_out_wei),
                    flash_fee_wei,
                    Some(gross_profit_wei),
                    cost,
                    VerificationRejection::PriorityFeeBelowMinimum {
                        observed_wei: obs,
                        min_required_wei: min_tip,
                    },
                );
            }
            None => {
                return reject_report(
                    candidate,
                    evaluation_block,
                    Some(verified_leg1_out_wei),
                    Some(verified_leg2_out_wei),
                    flash_fee_wei,
                    Some(gross_profit_wei),
                    cost,
                    VerificationRejection::IncompleteCostEvidence {
                        missing: vec!["priority_fee_per_gas".to_string()],
                    },
                );
            }
            _ => {}
        }
    }

    let quote_divergence_wei = match candidate.quoted_leg2_out_wei {
        Some(q) => i128::try_from(verified_leg2_out_wei)
            .ok()
            .zip(i128::try_from(q).ok())
            .map(|(v, qi)| v - qi),
        None => None,
    };

    if gross_profit_wei <= total_cost_wei {
        let pre_tax_net = i128::try_from(gross_profit_wei)
            .ok()
            .zip(i128::try_from(total_cost_wei).ok())
            .map(|(g, c)| g - c);
        return OpportunityVerificationReport {
            chain_id: candidate.chain_id,
            signal_block: candidate.block_number,
            evaluation_block,
            symbol: candidate.symbol.clone(),
            loan_amount_wei: candidate.loan_amount_wei,
            verified_leg1_out_wei: Some(verified_leg1_out_wei),
            verified_leg2_out_wei: Some(verified_leg2_out_wei),
            quote_divergence_wei,
            flash_fee_wei,
            gross_profit_after_flash_wei: Some(gross_profit_wei),
            cost_completeness: cost.completeness.clone(),
            total_cost_wei: Some(total_cost_wei),
            cost_is_actual_only,
            pre_tax_net_wei: pre_tax_net,
            tax_reserve_wei: Some(0),
            post_tax_net_wei: pre_tax_net,
            verdict: VerificationVerdict::Rejected(
                VerificationRejection::UnprofitableAfterTxCost {
                    gross_profit_wei,
                    total_cost_wei,
                },
            ),
        };
    }

    let pre_tax_wei = gross_profit_wei - total_cost_wei;
    let post_tax_wei = ((pre_tax_wei as f64) * POST_TAX_RETENTION).floor().max(0.0) as u128;
    let tax_reserve_wei = pre_tax_wei.saturating_sub(post_tax_wei);

    let verdict = if post_tax_wei < policy.min_net_profit_wei {
        VerificationVerdict::Rejected(VerificationRejection::BelowMinNetProfit {
            post_tax_net_wei: post_tax_wei,
            min_required_wei: policy.min_net_profit_wei,
        })
    } else {
        VerificationVerdict::VerifiedProfitable
    };

    OpportunityVerificationReport {
        chain_id: candidate.chain_id,
        signal_block: candidate.block_number,
        evaluation_block,
        symbol: candidate.symbol.clone(),
        loan_amount_wei: candidate.loan_amount_wei,
        verified_leg1_out_wei: Some(verified_leg1_out_wei),
        verified_leg2_out_wei: Some(verified_leg2_out_wei),
        quote_divergence_wei,
        flash_fee_wei,
        gross_profit_after_flash_wei: Some(gross_profit_wei),
        cost_completeness: cost.completeness.clone(),
        total_cost_wei: Some(total_cost_wei),
        cost_is_actual_only,
        pre_tax_net_wei: i128::try_from(pre_tax_wei).ok(),
        tax_reserve_wei: Some(tax_reserve_wei),
        post_tax_net_wei: i128::try_from(post_tax_wei).ok(),
        verdict,
    }
}

/// Independently quotes a single swap leg at exact `block_id` via read-only RPC.
pub async fn quote_leg_at_block<P, T>(
    provider: &P,
    leg: &VerifiedSwapLeg,
    token_in: Address,
    token_out: Address,
    amount_in: u128,
    block_id: BlockId,
) -> Result<u128>
where
    P: Provider<T>,
    T: Transport + Clone,
{
    let amt_u256 = U256::from(amount_in);
    let out_u256 = match leg.protocol {
        PoolProtocol::UniswapV2 => {
            let router = IV2RouterVerify::new(leg.router_or_quoter, provider);
            let res = router
                .getAmountsOut(amt_u256, vec![token_in, token_out])
                .block(block_id)
                .call()
                .await
                .context("UniswapV2 getAmountsOut failed")?;
            *res.amounts.last().context("Empty V2 amountsOut")?
        }
        PoolProtocol::UniswapV3 => {
            let quoter = IV3QuoterVerify::new(leg.router_or_quoter, provider);
            let fee = u32::try_from(leg.fee_or_tick_spacing)
                .context("Invalid V3 fee tier")?;
            let res = quoter
                .quoteExactInputSingle(IV3QuoterVerify::QuoteExactInputSingleParams {
                    tokenIn: token_in,
                    tokenOut: token_out,
                    amountIn: amt_u256,
                    fee: U24::from(fee),
                    sqrtPriceLimitX96: U160::ZERO,
                })
                .block(block_id)
                .call()
                .await
                .context("UniswapV3 quoteExactInputSingle failed")?;
            res.amountOut
        }
        PoolProtocol::AerodromeV2 => {
            let router = IAeroV2RouterVerify::new(leg.router_or_quoter, provider);
            let res = router
                .getAmountsOut(
                    amt_u256,
                    vec![IAeroV2RouterVerify::Route {
                        from: token_in,
                        to: token_out,
                        stable: leg.stable,
                        factory: leg.factory,
                    }],
                )
                .block(block_id)
                .call()
                .await
                .context("AerodromeV2 getAmountsOut failed")?;
            *res.amounts.last().context("Empty AeroV2 amountsOut")?
        }
        PoolProtocol::AerodromeCL => {
            let quoter = IAeroClQuoterVerify::new(leg.router_or_quoter, provider);
            let ts = I24::try_from(leg.fee_or_tick_spacing)
                .context("Invalid AeroCL tickSpacing")?;
            let res = quoter
                .quoteExactInputSingle(IAeroClQuoterVerify::QuoteExactInputSingleParams {
                    tokenIn: token_in,
                    tokenOut: token_out,
                    amountIn: amt_u256,
                    tickSpacing: ts,
                    sqrtPriceLimitX96: U160::ZERO,
                })
                .block(block_id)
                .call()
                .await
                .context("AerodromeCL quoteExactInputSingle failed")?;
            res.amountOut
        }
    };
    u128::try_from(out_u256).context("Quote amountOut overflows u128")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pool_state::{PoolId, ProtocolPoolState, TickMapCompleteness};
    use crate::tx_cost::{reconstruct_tx_cost_from_parts, CostSource, RawReceiptCostFields};
    use alloy::primitives::B256;
    use std::collections::BTreeMap;

    fn addr(b: u8) -> Address {
        Address::repeat_byte(b)
    }

    fn hash(b: u8) -> B256 {
        B256::repeat_byte(b)
    }

    fn ready_store(block: u64, cl_complete: bool) -> (PoolStateStore, Address, Address) {
        let mut store = PoolStateStore::new(8453);
        let p1 = PoolId::new(
            8453,
            addr(0x10),
            PoolProtocol::UniswapV2,
            addr(0x01),
            addr(0x02),
            Some(30),
            None,
            None,
            None,
        )
        .unwrap();
        let p2 = PoolId::new(
            8453,
            addr(0x20),
            PoolProtocol::UniswapV3,
            addr(0x01),
            addr(0x02),
            None,
            Some(500),
            None,
            Some(10),
        )
        .unwrap();
        store
            .initialize_pool(
                p1,
                ProtocolPoolState::UniswapV2 {
                    reserve0: 1_000_000,
                    reserve1: 1_000_000,
                    block_timestamp_last: 1,
                },
                block,
                hash(block as u8),
            )
            .unwrap();
        let tc = if cl_complete {
            TickMapCompleteness::Complete {
                word_min: -347,
                word_max: 346,
                initialized_ticks: 0,
            }
        } else {
            TickMapCompleteness::Incomplete {
                reason: "missing ticks".to_string(),
            }
        };
        store
            .initialize_pool(
                p2,
                ProtocolPoolState::UniswapV3 {
                    sqrt_price_x96: U256::from(1000_u64),
                    tick: 0,
                    liquidity: 50_000,
                    tick_spacing: 10,
                    tick_completeness: tc,
                    ticks: BTreeMap::new(),
                },
                block,
                hash(block as u8),
            )
            .unwrap();
        (store, addr(0x10), addr(0x20))
    }

    fn sample_candidate(pool1: Address, pool2: Address, block: u64) -> OpportunityCandidate {
        OpportunityCandidate {
            chain_id: 8453,
            block_number: block,
            symbol: "WETH/USDC".to_string(),
            borrow_token: addr(0x01),
            intermediate_token: addr(0x02),
            loan_amount_wei: 1_000_000_000_000_000_000, // 1 ETH
            leg1: VerifiedSwapLeg {
                pool: pool1,
                protocol: PoolProtocol::UniswapV2,
                router_or_quoter: addr(0x30),
                factory: Address::ZERO,
                fee_or_tick_spacing: 0,
                stable: false,
            },
            leg2: VerifiedSwapLeg {
                pool: pool2,
                protocol: PoolProtocol::UniswapV3,
                router_or_quoter: addr(0x40),
                factory: Address::ZERO,
                fee_or_tick_spacing: 500,
                stable: false,
            },
            flash_loan_fee_bps: 0,
            quoted_leg1_out_wei: Some(2_000_000),
            quoted_leg2_out_wei: Some(1_001_000_000_000_000_000),
        }
    }

    fn complete_cost(l2_wei: u128, l1_wei: u128) -> TransactionCostBreakdown {
        let receipt = RawReceiptCostFields {
            block_number: Some(100),
            tx_index: Some(0),
            status: Some(true),
            gas_used: Some(200_000),
            effective_gas_price_wei: Some(l2_wei / 200_000),
            l1_fee_wei: Some(l1_wei),
            l1_gas_used: None,
            l1_gas_price_wei: None,
            l1_fee_scalar: None,
        };
        reconstruct_tx_cost_from_parts(
            8453,
            hash(0xaa),
            &receipt,
            Some((l2_wei / 200_000) / 2),
            None,
            None,
        )
    }

    #[test]
    fn test_verified_profitable_opportunity_passes_all_gates() {
        let (store, p1, p2) = ready_store(100, true);
        let cand = sample_candidate(p1, p2, 100);
        let cost = complete_cost(100_000_000_000_000, 10_000_000_000_000); // 0.00011 ETH total cost
        let policy = VerificationPolicy {
            max_signal_age_blocks: 2,
            min_net_profit_wei: 100_000_000_000_000,
            allow_estimate_assisted_costs: false,
            min_priority_fee_per_gas_wei: None,
        };
        // Gross = 0.001 ETH, cost = 0.00011 ETH -> pre-tax = 0.00089 ETH -> post-tax ~ 0.00061232 ETH
        let report = verify_opportunity_with_evidence(
            &cand,
            101,
            &store,
            2_000_000,
            1_001_000_000_000_000_000,
            &cost,
            &policy,
        );
        assert_eq!(report.verdict, VerificationVerdict::VerifiedProfitable);
        assert!(report.cost_is_actual_only);
        assert_eq!(report.total_cost_wei, Some(110_000_000_000_000));
        assert_eq!(report.pre_tax_net_wei, Some(890_000_000_000_000));
        assert!(report.post_tax_net_wei.unwrap() > 600_000_000_000_000);
    }

    #[test]
    fn test_incomplete_cl_tick_map_rejects_even_with_huge_spread() {
        let (store, p1, p2) = ready_store(100, false);
        let cand = sample_candidate(p1, p2, 100);
        let cost = complete_cost(100_000_000_000_000, 10_000_000_000_000);
        let policy = VerificationPolicy {
            max_signal_age_blocks: 2,
            min_net_profit_wei: 1,
            allow_estimate_assisted_costs: true,
            min_priority_fee_per_gas_wei: None,
        };
        let report = verify_opportunity_with_evidence(
            &cand,
            100,
            &store,
            2_000_000,
            1_100_000_000_000_000_000,
            &cost,
            &policy,
        );
        assert!(matches!(
            report.verdict,
            VerificationVerdict::Rejected(VerificationRejection::PoolStateUnavailable {
                pool,
                reason: UnavailableReason::IncompleteTickMap { .. }
            }) if pool == p2
        ));
    }

    #[test]
    fn test_incomplete_cost_evidence_fails_closed() {
        let (store, p1, p2) = ready_store(100, true);
        let cand = sample_candidate(p1, p2, 100);
        let receipt = RawReceiptCostFields {
            block_number: Some(100),
            tx_index: Some(0),
            status: Some(true),
            gas_used: Some(200_000),
            effective_gas_price_wei: Some(1_000_000),
            l1_fee_wei: None,
            l1_gas_used: None,
            l1_gas_price_wei: None,
            l1_fee_scalar: None,
        };
        let incomplete_cost = reconstruct_tx_cost_from_parts(
            8453,
            hash(0xbb),
            &receipt,
            Some(500_000),
            None,
            Some("oracle unavailable"),
        );
        let policy = VerificationPolicy {
            max_signal_age_blocks: 2,
            min_net_profit_wei: 1,
            allow_estimate_assisted_costs: true,
            min_priority_fee_per_gas_wei: None,
        };
        let report = verify_opportunity_with_evidence(
            &cand,
            100,
            &store,
            2_000_000,
            1_001_000_000_000_000_000,
            &incomplete_cost,
            &policy,
        );
        assert!(matches!(
            report.verdict,
            VerificationVerdict::Rejected(VerificationRejection::IncompleteCostEvidence { .. })
        ));
        assert_eq!(report.total_cost_wei, None);
    }

    #[test]
    fn test_unprofitable_after_tx_cost_and_stale_signal_rejected() {
        let (store, p1, p2) = ready_store(100, true);
        let cand = sample_candidate(p1, p2, 100);
        // Gross = 0.0001 ETH, cost = 0.0005 ETH -> unprofitable!
        let cost = complete_cost(400_000_000_000_000, 100_000_000_000_000);
        let policy = VerificationPolicy {
            max_signal_age_blocks: 2,
            min_net_profit_wei: 1,
            allow_estimate_assisted_costs: false,
            min_priority_fee_per_gas_wei: None,
        };
        let report = verify_opportunity_with_evidence(
            &cand,
            101,
            &store,
            2_000_000,
            1_000_100_000_000_000_000,
            &cost,
            &policy,
        );
        assert!(matches!(
            report.verdict,
            VerificationVerdict::Rejected(VerificationRejection::UnprofitableAfterTxCost { .. })
        ));
        assert_eq!(report.pre_tax_net_wei, Some(-400_000_000_000_000));

        // Stale evaluation block 103 > 100 + 2
        let stale = verify_opportunity_with_evidence(
            &cand,
            103,
            &store,
            2_000_000,
            1_010_000_000_000_000_000,
            &cost,
            &policy,
        );
        assert!(matches!(
            stale.verdict,
            VerificationVerdict::Rejected(VerificationRejection::StaleSignal { .. })
        ));

        // Estimate-assisted costs rejected when policy disallows estimates
        let est_receipt = RawReceiptCostFields {
            block_number: Some(100),
            tx_index: Some(0),
            status: Some(true),
            gas_used: Some(200_000),
            effective_gas_price_wei: Some(1_000_000),
            l1_fee_wei: None,
            l1_gas_used: None,
            l1_gas_price_wei: None,
            l1_fee_scalar: None,
        };
        let est_cost = reconstruct_tx_cost_from_parts(
            8453,
            hash(0xcc),
            &est_receipt,
            Some(500_000),
            Some((10_000_000, CostSource::EstimatedGasPriceOracleRawTx)),
            None,
        );
        let est_rejected = verify_opportunity_with_evidence(
            &cand,
            100,
            &store,
            2_000_000,
            1_010_000_000_000_000_000,
            &est_cost,
            &policy,
        );
        assert!(matches!(
            est_rejected.verdict,
            VerificationVerdict::Rejected(
                VerificationRejection::EstimateAssistedCostsDisallowed { .. }
            )
        ));
    }
}
