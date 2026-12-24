use crate::pool_state::{PoolId, PoolProtocol, PoolStateStore, UnavailableReason};
use crate::tx_cost::{CostCompleteness, TransactionCostBreakdown};
use alloy::eips::BlockId;
use alloy::primitives::{
    aliases::{I24, U24},
    Address, U160, U256,
};
use alloy::providers::Provider;
use alloy::sol;
use alloy::transports::Transport;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

/// Exact Indian VDA post-tax retention ratio: 1 - 0.312 = 0.688 = 688 / 1000.
pub const POST_TAX_RETENTION_NUMERATOR: u128 = 688;
pub const POST_TAX_RETENTION_DENOMINATOR: u128 = 1_000;

sol! {
    #[sol(rpc)]
    interface IV2RouterVerify {
        function factory() external view returns (address);
        function getAmountsOut(uint256 amountIn, address[] calldata path) external view returns (uint256[] memory amounts);
    }

    #[sol(rpc)]
    interface IV2FactoryVerify {
        function getPair(address tokenA, address tokenB) external view returns (address pair);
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
        function factory() external view returns (address);
        function quoteExactInputSingle(QuoteExactInputSingleParams memory params)
            external
            returns (uint256 amountOut, uint160 sqrtPriceX96After, uint32 initializedTicksCrossed, uint256 gasEstimate);
    }

    #[sol(rpc)]
    interface IV3FactoryVerify {
        function getPool(address tokenA, address tokenB, uint24 fee) external view returns (address pool);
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
    interface IAeroV2FactoryVerify {
        function getPool(address tokenA, address tokenB, bool stable) external view returns (address pool);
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
        function factory() external view returns (address);
        function quoteExactInputSingle(QuoteExactInputSingleParams memory params)
            external
            returns (uint256 amountOut, uint160 sqrtPriceX96After, uint32 initializedTicksCrossed, uint256 gasEstimate);
    }

    #[sol(rpc)]
    interface IAeroClFactoryVerify {
        function getPool(address tokenA, address tokenB, int24 tickSpacing) external view returns (address pool);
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
    ChainIdMismatch {
        candidate_chain_id: u64,
        store_chain_id: u64,
    },
    SelfArbitrageSamePool {
        pool: Address,
    },
    ZeroLoanAmount,
    EvaluationBeforeSignalBlock {
        signal_block: u64,
        evaluation_block: u64,
    },
    StaleSignal {
        signal_block: u64,
        evaluation_block: u64,
        max_age_blocks: u64,
    },
    PoolStateUnavailable {
        pool: Address,
        reason: UnavailableReason,
    },
    PoolQuoteIdentityMismatch {
        leg: String,
        pool: Address,
        detail: String,
    },
    QuoteVerificationFailed {
        leg: String,
        detail: String,
    },
    ArithmeticOverflow {
        context: String,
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
    pub flash_fee_wei: Option<u128>,
    pub gross_profit_after_flash_wei: Option<u128>,
    pub cost_completeness: CostCompleteness,
    pub total_cost_wei: Option<u128>,
    pub cost_is_actual_only: bool,
    pub pre_tax_net_wei: Option<i128>,
    pub tax_reserve_wei: Option<u128>,
    pub post_tax_net_wei: Option<i128>,
    pub verdict: VerificationVerdict,
}

/// Computes `(post_tax_net_wei, tax_reserve_wei)` using exact checked integer rational arithmetic
/// (`POST_TAX_RETENTION_NUMERATOR / POST_TAX_RETENTION_DENOMINATOR = 688 / 1000`), rounding
/// `post_tax_net_wei` conservatively downward (floor) and `tax_reserve_wei` conservatively upward.
pub fn compute_post_tax_net_wei(pre_tax_wei: u128) -> Result<(u128, u128)> {
    let scaled = U256::from(pre_tax_wei)
        .checked_mul(U256::from(POST_TAX_RETENTION_NUMERATOR))
        .context("Tax retention U256 multiplication overflow")?;
    let post_u256 = scaled / U256::from(POST_TAX_RETENTION_DENOMINATOR);
    let post_tax_wei = u128::try_from(post_u256).context("Post-tax value overflows u128")?;
    let tax_reserve_wei = pre_tax_wei
        .checked_sub(post_tax_wei)
        .context("Tax reserve subtraction underflow")?;
    Ok((post_tax_wei, tax_reserve_wei))
}

fn checked_flash_fee_wei(loan_amount_wei: u128, flash_loan_fee_bps: u128) -> Result<u128> {
    if flash_loan_fee_bps == 0 {
        return Ok(0);
    }
    let prod = loan_amount_wei
        .checked_mul(flash_loan_fee_bps)
        .context("flash_fee_wei multiplication overflowed u128")?;
    let quot = prod / 10_000;
    let rem = prod % 10_000;
    if rem == 0 {
        Ok(quot)
    } else {
        quot.checked_add(1)
            .context("flash_fee_wei ceiling rounding overflowed u128")
    }
}

fn validate_pool_id_against_leg(
    pool_id: &PoolId,
    chain_id: u64,
    leg: &VerifiedSwapLeg,
    token_in: Address,
    token_out: Address,
) -> std::result::Result<(), String> {
    if pool_id.chain_id != chain_id {
        return Err(format!(
            "pool chain_id {} != candidate chain_id {chain_id}",
            pool_id.chain_id
        ));
    }
    if pool_id.address != leg.pool {
        return Err(format!(
            "pool address {:?} != leg.pool {:?}",
            pool_id.address, leg.pool
        ));
    }
    if pool_id.protocol != leg.protocol {
        return Err(format!(
            "pool protocol {:?} != leg.protocol {:?}",
            pool_id.protocol, leg.protocol
        ));
    }
    if token_in == token_out {
        return Err("token_in and token_out must be distinct".to_string());
    }
    let (expected_t0, expected_t1) = if token_in < token_out {
        (token_in, token_out)
    } else {
        (token_out, token_in)
    };
    if pool_id.token0 != expected_t0 || pool_id.token1 != expected_t1 {
        return Err(format!(
            "pool tokens ({:?}, {:?}) != requested pair ({:?}, {:?})",
            pool_id.token0, pool_id.token1, expected_t0, expected_t1
        ));
    }
    match leg.protocol {
        PoolProtocol::UniswapV2 => {
            if leg.fee_or_tick_spacing != 0 || leg.stable {
                return Err(format!(
                    "UniswapV2 leg cannot specify fee_or_tick_spacing={} or stable={}",
                    leg.fee_or_tick_spacing, leg.stable
                ));
            }
        }
        PoolProtocol::UniswapV3 => {
            let Ok(leg_fee) = u32::try_from(leg.fee_or_tick_spacing) else {
                return Err(format!(
                    "UniswapV3 leg has negative fee_or_tick_spacing {}",
                    leg.fee_or_tick_spacing
                ));
            };
            if pool_id.fee_tier != Some(leg_fee) {
                return Err(format!(
                    "UniswapV3 pool fee_tier {:?} != leg fee {leg_fee}",
                    pool_id.fee_tier
                ));
            }
        }
        PoolProtocol::AerodromeV2 => {
            if pool_id.stable != Some(leg.stable) {
                return Err(format!(
                    "AerodromeV2 pool stable {:?} != leg stable {}",
                    pool_id.stable, leg.stable
                ));
            }
            if leg.factory == Address::ZERO {
                return Err("AerodromeV2 leg requires non-zero factory".to_string());
            }
        }
        PoolProtocol::AerodromeCL => {
            if pool_id.tick_spacing != Some(leg.fee_or_tick_spacing) {
                return Err(format!(
                    "AerodromeCL pool tick_spacing {:?} != leg tick_spacing {}",
                    pool_id.tick_spacing, leg.fee_or_tick_spacing
                ));
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn reject_report(
    candidate: &OpportunityCandidate,
    evaluation_block: u64,
    verified_leg1_out_wei: Option<u128>,
    verified_leg2_out_wei: Option<u128>,
    flash_fee_wei: Option<u128>,
    gross_profit_after_flash_wei: Option<u128>,
    cost: &TransactionCostBreakdown,
    rejection: VerificationRejection,
) -> OpportunityVerificationReport {
    let quote_divergence_wei = match (verified_leg2_out_wei, candidate.quoted_leg2_out_wei) {
        (Some(v), Some(q)) => i128::try_from(v)
            .ok()
            .zip(i128::try_from(q).ok())
            .and_then(|(vi, qi)| vi.checked_sub(qi)),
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
    if pool_store.chain_id() != candidate.chain_id {
        return reject_report(
            candidate,
            evaluation_block,
            Some(verified_leg1_out_wei),
            Some(verified_leg2_out_wei),
            None,
            None,
            cost,
            VerificationRejection::ChainIdMismatch {
                candidate_chain_id: candidate.chain_id,
                store_chain_id: pool_store.chain_id(),
            },
        );
    }

    let flash_fee_wei =
        match checked_flash_fee_wei(candidate.loan_amount_wei, candidate.flash_loan_fee_bps) {
            Ok(f) => f,
            Err(e) => {
                return reject_report(
                    candidate,
                    evaluation_block,
                    Some(verified_leg1_out_wei),
                    Some(verified_leg2_out_wei),
                    None,
                    None,
                    cost,
                    VerificationRejection::ArithmeticOverflow {
                        context: e.to_string(),
                    },
                );
            }
        };

    if candidate.loan_amount_wei == 0 {
        return reject_report(
            candidate,
            evaluation_block,
            Some(verified_leg1_out_wei),
            Some(verified_leg2_out_wei),
            Some(flash_fee_wei),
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
            Some(flash_fee_wei),
            None,
            cost,
            VerificationRejection::SelfArbitrageSamePool {
                pool: candidate.leg1.pool,
            },
        );
    }

    let Some(signal_age) = evaluation_block.checked_sub(candidate.block_number) else {
        return reject_report(
            candidate,
            evaluation_block,
            Some(verified_leg1_out_wei),
            Some(verified_leg2_out_wei),
            Some(flash_fee_wei),
            None,
            cost,
            VerificationRejection::EvaluationBeforeSignalBlock {
                signal_block: candidate.block_number,
                evaluation_block,
            },
        );
    };

    if signal_age > policy.max_signal_age_blocks {
        return reject_report(
            candidate,
            evaluation_block,
            Some(verified_leg1_out_wei),
            Some(verified_leg2_out_wei),
            Some(flash_fee_wei),
            None,
            cost,
            VerificationRejection::StaleSignal {
                signal_block: candidate.block_number,
                evaluation_block,
                max_age_blocks: policy.max_signal_age_blocks,
            },
        );
    }

    // Fail closed if either pool is unavailable/incomplete OR if its PoolId does not match the leg.
    for (leg_name, leg, t_in, t_out) in [
        (
            "leg1",
            &candidate.leg1,
            candidate.borrow_token,
            candidate.intermediate_token,
        ),
        (
            "leg2",
            &candidate.leg2,
            candidate.intermediate_token,
            candidate.borrow_token,
        ),
    ] {
        let rec = match pool_store.usable_pool_state(&leg.pool, candidate.block_number) {
            Ok(r) => r,
            Err(reason) => {
                return reject_report(
                    candidate,
                    evaluation_block,
                    Some(verified_leg1_out_wei),
                    Some(verified_leg2_out_wei),
                    Some(flash_fee_wei),
                    None,
                    cost,
                    VerificationRejection::PoolStateUnavailable {
                        pool: leg.pool,
                        reason,
                    },
                );
            }
        };
        if let Err(detail) =
            validate_pool_id_against_leg(&rec.id, candidate.chain_id, leg, t_in, t_out)
        {
            return reject_report(
                candidate,
                evaluation_block,
                Some(verified_leg1_out_wei),
                Some(verified_leg2_out_wei),
                Some(flash_fee_wei),
                None,
                cost,
                VerificationRejection::PoolQuoteIdentityMismatch {
                    leg: leg_name.to_string(),
                    pool: leg.pool,
                    detail,
                },
            );
        }
    }

    let Some(repayment_wei) = candidate.loan_amount_wei.checked_add(flash_fee_wei) else {
        return reject_report(
            candidate,
            evaluation_block,
            Some(verified_leg1_out_wei),
            Some(verified_leg2_out_wei),
            Some(flash_fee_wei),
            None,
            cost,
            VerificationRejection::ArithmeticOverflow {
                context: "repayment_wei addition overflowed u128".to_string(),
            },
        );
    };

    if verified_leg2_out_wei <= repayment_wei {
        return reject_report(
            candidate,
            evaluation_block,
            Some(verified_leg1_out_wei),
            Some(verified_leg2_out_wei),
            Some(flash_fee_wei),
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
                    Some(flash_fee_wei),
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
                    Some(flash_fee_wei),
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
                        Some(flash_fee_wei),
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
                Some(flash_fee_wei),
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
                    Some(flash_fee_wei),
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
                    Some(flash_fee_wei),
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
            .and_then(|(v, qi)| v.checked_sub(qi)),
        None => None,
    };

    if gross_profit_wei <= total_cost_wei {
        let pre_tax_net = i128::try_from(gross_profit_wei)
            .ok()
            .zip(i128::try_from(total_cost_wei).ok())
            .and_then(|(g, c)| g.checked_sub(c));
        return OpportunityVerificationReport {
            chain_id: candidate.chain_id,
            signal_block: candidate.block_number,
            evaluation_block,
            symbol: candidate.symbol.clone(),
            loan_amount_wei: candidate.loan_amount_wei,
            verified_leg1_out_wei: Some(verified_leg1_out_wei),
            verified_leg2_out_wei: Some(verified_leg2_out_wei),
            quote_divergence_wei,
            flash_fee_wei: Some(flash_fee_wei),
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
    let (post_tax_wei, tax_reserve_wei) = match compute_post_tax_net_wei(pre_tax_wei) {
        Ok(res) => res,
        Err(e) => {
            return reject_report(
                candidate,
                evaluation_block,
                Some(verified_leg1_out_wei),
                Some(verified_leg2_out_wei),
                Some(flash_fee_wei),
                Some(gross_profit_wei),
                cost,
                VerificationRejection::ArithmeticOverflow {
                    context: e.to_string(),
                },
            );
        }
    };

    let (Ok(pre_tax_i128), Ok(post_tax_i128)) =
        (i128::try_from(pre_tax_wei), i128::try_from(post_tax_wei))
    else {
        return reject_report(
            candidate,
            evaluation_block,
            Some(verified_leg1_out_wei),
            Some(verified_leg2_out_wei),
            Some(flash_fee_wei),
            Some(gross_profit_wei),
            cost,
            VerificationRejection::ArithmeticOverflow {
                context: "pre_tax_wei or post_tax_wei exceeds i128::MAX".to_string(),
            },
        );
    };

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
        flash_fee_wei: Some(flash_fee_wei),
        gross_profit_after_flash_wei: Some(gross_profit_wei),
        cost_completeness: cost.completeness.clone(),
        total_cost_wei: Some(total_cost_wei),
        cost_is_actual_only,
        pre_tax_net_wei: Some(pre_tax_i128),
        tax_reserve_wei: Some(tax_reserve_wei),
        post_tax_net_wei: Some(post_tax_i128),
        verdict,
    }
}

/// Verifies on-chain at `block_id` that `leg.router_or_quoter` and `leg.factory` resolve
/// `(token_in, token_out, params)` to the exact `leg.pool` address.
pub async fn verify_leg_pool_deployment_at_block<P, T>(
    provider: &P,
    leg: &VerifiedSwapLeg,
    token_in: Address,
    token_out: Address,
    block_id: BlockId,
) -> Result<()>
where
    P: Provider<T>,
    T: Transport + Clone,
{
    if leg.pool == Address::ZERO {
        bail!("leg.pool must be non-zero");
    }
    if leg.factory == Address::ZERO {
        bail!("leg.factory must be non-zero to verify exact pool-to-quote identity");
    }
    if token_in == token_out {
        bail!("token_in and token_out must be distinct");
    }

    let resolved_pool = match leg.protocol {
        PoolProtocol::UniswapV2 => {
            let router = IV2RouterVerify::new(leg.router_or_quoter, provider);
            let router_factory = router
                .factory()
                .block(block_id)
                .call()
                .await
                .context("V2 router.factory() call failed")?
                ._0;
            if router_factory != leg.factory {
                bail!(
                    "V2 router factory {router_factory:?} != expected leg.factory {:?}",
                    leg.factory
                );
            }
            let factory = IV2FactoryVerify::new(leg.factory, provider);
            factory
                .getPair(token_in, token_out)
                .block(block_id)
                .call()
                .await
                .context("V2 factory.getPair() call failed")?
                .pair
        }
        PoolProtocol::UniswapV3 => {
            let quoter = IV3QuoterVerify::new(leg.router_or_quoter, provider);
            let quoter_factory = quoter
                .factory()
                .block(block_id)
                .call()
                .await
                .context("V3 quoter.factory() call failed")?
                ._0;
            if quoter_factory != leg.factory {
                bail!(
                    "V3 quoter factory {quoter_factory:?} != expected leg.factory {:?}",
                    leg.factory
                );
            }
            let fee = u32::try_from(leg.fee_or_tick_spacing).context("Invalid V3 fee tier")?;
            let factory = IV3FactoryVerify::new(leg.factory, provider);
            factory
                .getPool(token_in, token_out, U24::from(fee))
                .block(block_id)
                .call()
                .await
                .context("V3 factory.getPool() call failed")?
                .pool
        }
        PoolProtocol::AerodromeV2 => {
            let factory = IAeroV2FactoryVerify::new(leg.factory, provider);
            factory
                .getPool(token_in, token_out, leg.stable)
                .block(block_id)
                .call()
                .await
                .context("AeroV2 factory.getPool() call failed")?
                .pool
        }
        PoolProtocol::AerodromeCL => {
            let quoter = IAeroClQuoterVerify::new(leg.router_or_quoter, provider);
            let quoter_factory = quoter
                .factory()
                .block(block_id)
                .call()
                .await
                .context("AeroCL quoter.factory() call failed")?
                ._0;
            if quoter_factory != leg.factory {
                bail!(
                    "AeroCL quoter factory {quoter_factory:?} != expected leg.factory {:?}",
                    leg.factory
                );
            }
            let ts =
                I24::try_from(leg.fee_or_tick_spacing).context("Invalid AeroCL tickSpacing")?;
            let factory = IAeroClFactoryVerify::new(leg.factory, provider);
            factory
                .getPool(token_in, token_out, ts)
                .block(block_id)
                .call()
                .await
                .context("AeroCL factory.getPool() call failed")?
                .pool
        }
    };

    if resolved_pool != leg.pool {
        bail!(
            "Exact pool-to-quote identity mismatch: factory {:?} resolved ({token_in:?}, {token_out:?}) to {resolved_pool:?}, expected leg.pool {:?}",
            leg.factory,
            leg.pool
        );
    }
    Ok(())
}

/// Independently verifies exact pool-to-quote deployment identity and quotes a single swap leg at
/// exact `block_id` via read-only RPC.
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
    verify_leg_pool_deployment_at_block(provider, leg, token_in, token_out, block_id).await?;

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
            let fee = u32::try_from(leg.fee_or_tick_spacing).context("Invalid V3 fee tier")?;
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
            let ts =
                I24::try_from(leg.fee_or_tick_spacing).context("Invalid AeroCL tickSpacing")?;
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
    use alloy::sol_types::SolCall;
    use serde_json::{json, Value};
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
            loan_amount_wei: 1_000_000_000_000_000_000,
            leg1: VerifiedSwapLeg {
                pool: pool1,
                protocol: PoolProtocol::UniswapV2,
                router_or_quoter: addr(0x30),
                factory: addr(0x31),
                fee_or_tick_spacing: 0,
                stable: false,
            },
            leg2: VerifiedSwapLeg {
                pool: pool2,
                protocol: PoolProtocol::UniswapV3,
                router_or_quoter: addr(0x40),
                factory: addr(0x41),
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
        let cost = complete_cost(100_000_000_000_000, 10_000_000_000_000);
        let policy = VerificationPolicy {
            max_signal_age_blocks: 2,
            min_net_profit_wei: 100_000_000_000_000,
            allow_estimate_assisted_costs: false,
            min_priority_fee_per_gas_wei: None,
        };
        let report = verify_opportunity_with_evidence(
            &cand,
            102, // exact max_signal_age_blocks boundary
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
        assert_eq!(report.post_tax_net_wei, Some(612_320_000_000_000));
        assert_eq!(report.tax_reserve_wei, Some(277_680_000_000_000));
    }

    #[test]
    fn test_pool_quote_identity_mismatch_rejected() {
        let (store, p1, p2) = ready_store(100, true);
        let cost = complete_cost(100_000_000_000_000, 10_000_000_000_000);
        let policy = VerificationPolicy {
            max_signal_age_blocks: 2,
            min_net_profit_wei: 1,
            allow_estimate_assisted_costs: false,
            min_priority_fee_per_gas_wei: None,
        };

        // 1) Wrong fee tier on V3 leg2 (3000 vs initialized 500)
        let mut wrong_fee = sample_candidate(p1, p2, 100);
        wrong_fee.leg2.fee_or_tick_spacing = 3000;
        let r1 = verify_opportunity_with_evidence(
            &wrong_fee,
            100,
            &store,
            2_000_000,
            1_001_000_000_000_000_000,
            &cost,
            &policy,
        );
        assert!(matches!(
            r1.verdict,
            VerificationVerdict::Rejected(VerificationRejection::PoolQuoteIdentityMismatch { .. })
        ));

        // 2) Wrong token pair (intermediate_token = addr(0x99), not addr(0x02))
        let mut wrong_token = sample_candidate(p1, p2, 100);
        wrong_token.intermediate_token = addr(0x99);
        let r2 = verify_opportunity_with_evidence(
            &wrong_token,
            100,
            &store,
            2_000_000,
            1_001_000_000_000_000_000,
            &cost,
            &policy,
        );
        assert!(matches!(
            r2.verdict,
            VerificationVerdict::Rejected(VerificationRejection::PoolQuoteIdentityMismatch { .. })
        ));
    }

    #[test]
    fn test_integer_tax_arithmetic_precision_and_overflow() {
        // Small values & rounding boundaries (floor for post_tax, ceil for tax_reserve)
        assert_eq!(compute_post_tax_net_wei(0).unwrap(), (0, 0));
        assert_eq!(compute_post_tax_net_wei(1).unwrap(), (0, 1));
        assert_eq!(compute_post_tax_net_wei(1_000).unwrap(), (688, 312));
        assert_eq!(compute_post_tax_net_wei(1_001).unwrap(), (688, 313));

        // Large u128 where f64 loses precision (e.g. 10^30 + 123)
        let large = 1_000_000_000_000_000_000_000_000_000_123_u128;
        let (post, tax) = compute_post_tax_net_wei(large).unwrap();
        assert_eq!(post + tax, large);
        // Exact floor(large * 688 / 1000)
        let expected_post = (U256::from(large) * U256::from(688_u128)) / U256::from(1_000_u128);
        assert_eq!(U256::from(post), expected_post);

        // u128::MAX works without intermediate overflow
        let (max_post, max_tax) = compute_post_tax_net_wei(u128::MAX).unwrap();
        assert_eq!(max_post + max_tax, u128::MAX);

        // Verifier rejects when pre_tax_wei > i128::MAX (cannot represent in i128 report)
        let (store, p1, p2) = ready_store(100, true);
        let mut huge_cand = sample_candidate(p1, p2, 100);
        huge_cand.loan_amount_wei = 100;
        let cost = complete_cost(200_000, 100);
        let policy = VerificationPolicy {
            max_signal_age_blocks: 2,
            min_net_profit_wei: 1,
            allow_estimate_assisted_costs: false,
            min_priority_fee_per_gas_wei: None,
        };
        let overflow_rep = verify_opportunity_with_evidence(
            &huge_cand,
            100,
            &store,
            100,
            u128::MAX,
            &cost,
            &policy,
        );
        assert!(matches!(
            overflow_rep.verdict,
            VerificationVerdict::Rejected(VerificationRejection::ArithmeticOverflow { .. })
        ));
    }

    #[test]
    fn test_flash_fee_and_repayment_checked_overflow_rejected() {
        let (store, p1, p2) = ready_store(100, true);
        let cost = complete_cost(200_000, 100);
        let policy = VerificationPolicy {
            max_signal_age_blocks: 2,
            min_net_profit_wei: 1,
            allow_estimate_assisted_costs: false,
            min_priority_fee_per_gas_wei: None,
        };

        // Flash-fee multiplication overflow
        let mut mult_overflow = sample_candidate(p1, p2, 100);
        mult_overflow.loan_amount_wei = u128::MAX;
        mult_overflow.flash_loan_fee_bps = 2;
        let r1 = verify_opportunity_with_evidence(
            &mult_overflow,
            100,
            &store,
            100,
            u128::MAX,
            &cost,
            &policy,
        );
        assert!(matches!(
            r1.verdict,
            VerificationVerdict::Rejected(VerificationRejection::ArithmeticOverflow { .. })
        ));

        // Repayment addition overflow (loan_amount_wei = u128::MAX, flash_fee = 1 via bps=1? Wait:
        // u128::MAX * 1 / 10_000 fits, and loan + flash_fee overflows u128!)
        let mut add_overflow = sample_candidate(p1, p2, 100);
        add_overflow.loan_amount_wei = u128::MAX;
        add_overflow.flash_loan_fee_bps = 1;
        let r2 = verify_opportunity_with_evidence(
            &add_overflow,
            100,
            &store,
            100,
            u128::MAX,
            &cost,
            &policy,
        );
        assert!(matches!(
            r2.verdict,
            VerificationVerdict::Rejected(VerificationRejection::ArithmeticOverflow { .. })
        ));
    }

    #[test]
    fn test_incomplete_cl_tick_map_and_cost_evidence_fail_closed() {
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

        let (ready, _p1, _p2) = ready_store(100, true);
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
        let cost_rep = verify_opportunity_with_evidence(
            &cand,
            100,
            &ready,
            2_000_000,
            1_001_000_000_000_000_000,
            &incomplete_cost,
            &policy,
        );
        assert!(matches!(
            cost_rep.verdict,
            VerificationVerdict::Rejected(VerificationRejection::IncompleteCostEvidence { .. })
        ));
    }

    #[test]
    fn test_stale_signal_and_evaluation_before_signal_boundaries() {
        let (store, p1, p2) = ready_store(100, true);
        let cand = sample_candidate(p1, p2, 100);
        let cost = complete_cost(100_000_000_000_000, 10_000_000_000_000);
        let policy = VerificationPolicy {
            max_signal_age_blocks: 2,
            min_net_profit_wei: 1,
            allow_estimate_assisted_costs: false,
            min_priority_fee_per_gas_wei: None,
        };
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

        let before = verify_opportunity_with_evidence(
            &cand,
            99,
            &store,
            2_000_000,
            1_010_000_000_000_000_000,
            &cost,
            &policy,
        );
        assert!(matches!(
            before.verdict,
            VerificationVerdict::Rejected(
                VerificationRejection::EvaluationBeforeSignalBlock { .. }
            )
        ));

        // Estimate-assisted disallowed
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

    #[tokio::test]
    async fn test_rpc_quote_leg_rejects_pool_deployment_mismatch() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bind_addr = listener.local_addr().unwrap();
        let expected_factory = addr(0x41);
        let different_deployed_pool = addr(0x99); // Not leg.pool (0x20)!

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0_u8; 65536];
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let req_str = String::from_utf8_lossy(&buf[..n]);
                    let body_str = req_str.split("\r\n\r\n").nth(1).unwrap_or("");
                    let req_json: Value = serde_json::from_str(body_str).unwrap_or(Value::Null);
                    let id = req_json.get("id").cloned().unwrap_or(json!(1));
                    let data_hex = req_json["params"][0]["input"]
                        .as_str()
                        .or_else(|| req_json["params"][0]["data"].as_str())
                        .unwrap_or("");
                    let result = if data_hex.starts_with("0xc45a0155") {
                        // factory()
                        let encoded =
                            IV3QuoterVerify::factoryCall::abi_encode_returns(&(expected_factory,));
                        json!(format!("0x{}", alloy::hex::encode(encoded)))
                    } else {
                        // getPool() -> returns a DIFFERENT pool than leg.pool!
                        let encoded = IV3FactoryVerify::getPoolCall::abi_encode_returns(&(
                            different_deployed_pool,
                        ));
                        json!(format!("0x{}", alloy::hex::encode(encoded)))
                    };
                    let resp_body = serde_json::to_string(
                        &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                    )
                    .unwrap();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let url = format!("http://{bind_addr}");
        let provider = alloy::providers::ProviderBuilder::new().on_http(url.parse().unwrap());
        let leg = VerifiedSwapLeg {
            pool: addr(0x20),
            protocol: PoolProtocol::UniswapV3,
            router_or_quoter: addr(0x40),
            factory: expected_factory,
            fee_or_tick_spacing: 500,
            stable: false,
        };
        let err = quote_leg_at_block(
            &provider,
            &leg,
            addr(0x01),
            addr(0x02),
            1_000,
            BlockId::number(100),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("Exact pool-to-quote identity mismatch"),
            "unexpected error: {err:#}"
        );
    }
}
