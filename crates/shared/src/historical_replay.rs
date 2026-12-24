use crate::opportunity_verifier::{
    verify_opportunity_with_evidence, OpportunityCandidate, OpportunityVerificationReport,
    VerificationPolicy, VerificationRejection, VerificationVerdict, VerifiedSwapLeg,
};
use crate::pool_state::{
    BlockApplyOutcome, PoolId, PoolLogEvent, PoolProtocol, PoolStateStore, ProtocolPoolState,
};
use crate::tx_cost::{
    reconstruct_tx_cost_from_parts, CostSource, RawReceiptCostFields, TransactionCostBreakdown,
};
use alloy::primitives::{keccak256, Address, B256, U256};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const CODE_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EvidenceMode {
    /// Reconstructed from historical pool state/quotes and estimated transaction costs.
    /// Must never be treated as proof of actual executed net profit.
    HypotheticalSimulated,
    /// Matched against an actual on-chain transaction receipt and block header.
    ActualObservedExecution,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitialPoolSnapshot {
    pub id: PoolId,
    pub state: ProtocolPoolState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedPairQuote {
    pub pool: Address,
    pub token_in: Address,
    pub token_out: Address,
    pub amount_in_wei: u128,
    pub amount_out_wei: u128,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedBlockData {
    pub block_number: u64,
    pub block_hash: B256,
    pub parent_hash: B256,
    pub base_fee_per_gas_wei: Option<u128>,
    /// Optional historical L1 oracle estimate for representative execution calldata at this block.
    pub estimated_l1_fee_wei: Option<u128>,
    pub estimated_l1_fee_source: Option<CostSource>,
    pub events: Vec<PoolLogEvent>,
    /// Optional exact-block quotes recorded at this specific block (used for CL pools or cross-checking).
    pub recorded_quotes: Vec<RecordedPairQuote>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoricalReplayDataset {
    pub chain_id: u64,
    pub baseline_block: u64,
    pub baseline_block_hash: B256,
    pub initial_pools: Vec<InitialPoolSnapshot>,
    pub blocks: Vec<RecordedBlockData>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayRouteSpec {
    pub symbol: String,
    pub borrow_token: Address,
    pub intermediate_token: Address,
    pub leg1: VerifiedSwapLeg,
    pub leg2: VerifiedSwapLeg,
    pub flash_loan_fee_bps: u128,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayCostAssumptions {
    pub assumed_gas_units: u128,
    pub assumed_priority_fee_wei: u128,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvaluatedCandidateRecord {
    pub block_number: u64,
    pub evidence_mode: EvidenceMode,
    pub route_symbol: String,
    pub loan_amount_wei: u128,
    pub report: OpportunityVerificationReport,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoricalReplayReport {
    pub code_version: String,
    pub replay_manifest_hash: B256,
    pub chain_id: u64,
    pub baseline_block: u64,
    pub end_block: u64,
    pub evidence_mode: EvidenceMode,
    pub blocks_replayed: usize,
    pub blocks_with_gaps_or_reorgs: usize,
    pub candidates_evaluated: usize,
    pub candidates_with_gross_spread: usize,
    pub candidates_verified_profitable: usize,
    pub candidates_rejected: usize,
    pub rejection_breakdown: BTreeMap<String, usize>,
    pub total_hypothetical_post_tax_net_wei: i128,
    pub records: Vec<EvaluatedCandidateRecord>,
}

/// Computes exact Uniswap V2 constant-product output (`amountIn * 997 * rOut / (rIn * 1000 + amountIn * 997)`).
pub fn quote_v2_constant_product_out(
    pool_id: &PoolId,
    state: &ProtocolPoolState,
    token_in: Address,
    token_out: Address,
    amount_in: u128,
) -> Result<u128> {
    let ProtocolPoolState::UniswapV2 {
        reserve0, reserve1, ..
    } = state
    else {
        bail!("Expected UniswapV2 state for pool {:?}", pool_id.address);
    };
    if amount_in == 0 {
        return Ok(0);
    }
    let (r_in, r_out) = if token_in == pool_id.token0 && token_out == pool_id.token1 {
        (*reserve0, *reserve1)
    } else if token_in == pool_id.token1 && token_out == pool_id.token0 {
        (*reserve1, *reserve0)
    } else {
        bail!("Token pair ({token_in:?}, {token_out:?}) does not match pool {:?}", pool_id.address);
    };
    if r_in == 0 || r_out == 0 {
        return Ok(0);
    }
    let fee_bps = pool_id.fee_bps.unwrap_or(30) as u128;
    let fee_num = 10_000_u128.saturating_sub(fee_bps);
    let amt_in_with_fee = U256::from(amount_in) * U256::from(fee_num);
    let num = amt_in_with_fee * U256::from(r_out);
    let den = U256::from(r_in) * U256::from(10_000_u128) + amt_in_with_fee;
    if den.is_zero() {
        return Ok(0);
    }
    u128::try_from(num / den).context("V2 quote output overflows u128")
}

fn resolve_leg_out_at_block(
    store: &PoolStateStore,
    block_data: &RecordedBlockData,
    leg: &VerifiedSwapLeg,
    token_in: Address,
    token_out: Address,
    amount_in: u128,
) -> Result<u128> {
    let rec = store
        .usable_pool_state(&leg.pool, block_data.block_number)
        .map_err(|r| anyhow::anyhow!("Pool {:?} unavailable at block {}: {r:?}", leg.pool, block_data.block_number))?;

    // Prefer exact recorded quote for this block if present (e.g. CL quoter output at exact block).
    if let Some(q) = block_data.recorded_quotes.iter().find(|q| {
        q.pool == leg.pool
            && q.token_in == token_in
            && q.token_out == token_out
            && q.amount_in_wei == amount_in
    }) {
        return Ok(q.amount_out_wei);
    }

    match rec.id.protocol {
        PoolProtocol::UniswapV2 => {
            let state = rec.state.as_ref().context("Missing V2 state")?;
            quote_v2_constant_product_out(&rec.id, state, token_in, token_out, amount_in)
        }
        other => bail!(
            "No recorded exact-block quote for {other:?} pool {:?} at block {} (amount_in={amount_in})",
            leg.pool,
            block_data.block_number
        ),
    }
}

fn rejection_label(r: &VerificationRejection) -> &'static str {
    match r {
        VerificationRejection::ChainIdMismatch { .. } => "ChainIdMismatch",
        VerificationRejection::SelfArbitrageSamePool { .. } => "SelfArbitrageSamePool",
        VerificationRejection::ZeroLoanAmount => "ZeroLoanAmount",
        VerificationRejection::EvaluationBeforeSignalBlock { .. } => "EvaluationBeforeSignalBlock",
        VerificationRejection::StaleSignal { .. } => "StaleSignal",
        VerificationRejection::PoolStateUnavailable { .. } => "PoolStateUnavailable",
        VerificationRejection::PoolQuoteIdentityMismatch { .. } => "PoolQuoteIdentityMismatch",
        VerificationRejection::QuoteVerificationFailed { .. } => "QuoteVerificationFailed",
        VerificationRejection::ArithmeticOverflow { .. } => "ArithmeticOverflow",
        VerificationRejection::NoGrossSpreadAfterFlashFee { .. } => "NoGrossSpreadAfterFlashFee",
        VerificationRejection::IncompleteCostEvidence { .. } => "IncompleteCostEvidence",
        VerificationRejection::EstimateAssistedCostsDisallowed { .. } => {
            "EstimateAssistedCostsDisallowed"
        }
        VerificationRejection::PriorityFeeBelowMinimum { .. } => "PriorityFeeBelowMinimum",
        VerificationRejection::UnprofitableAfterTxCost { .. } => "UnprofitableAfterTxCost",
        VerificationRejection::BelowMinNetProfit { .. } => "BelowMinNetProfit",
    }
}

#[derive(Serialize)]
struct ReplayManifestPayload<'a> {
    code_version: &'a str,
    dataset: &'a HistoricalReplayDataset,
    routes: &'a [ReplayRouteSpec],
    loan_sizes_wei: &'a [u128],
    policy: &'a VerificationPolicy,
    cost_assumptions: &'a ReplayCostAssumptions,
}

pub fn compute_replay_manifest_hash(
    dataset: &HistoricalReplayDataset,
    routes: &[ReplayRouteSpec],
    loan_sizes_wei: &[u128],
    policy: &VerificationPolicy,
    cost_assumptions: &ReplayCostAssumptions,
) -> Result<B256> {
    let payload = ReplayManifestPayload {
        code_version: CODE_VERSION,
        dataset,
        routes,
        loan_sizes_wei,
        policy,
        cost_assumptions,
    };
    let bytes = serde_json::to_vec(&payload).context("Failed to serialize manifest")?;
    Ok(keccak256(&bytes))
}

/// Replays a recorded historical dataset strictly in chronological block order with zero
/// look-ahead bias: when evaluating block `b`, `PoolStateStore` has only processed blocks `<= b`.
pub fn replay_historical_dataset(
    dataset: &HistoricalReplayDataset,
    routes: &[ReplayRouteSpec],
    loan_sizes_wei: &[u128],
    policy: &VerificationPolicy,
    cost_assumptions: &ReplayCostAssumptions,
) -> Result<HistoricalReplayReport> {
    if dataset.blocks.is_empty() {
        bail!("HistoricalReplayDataset contains zero blocks");
    }
    for pair in dataset.blocks.windows(2) {
        if pair[1].block_number <= pair[0].block_number {
            bail!(
                "Dataset blocks must be strictly ascending: {} followed by {}",
                pair[0].block_number,
                pair[1].block_number
            );
        }
    }

    let manifest_hash =
        compute_replay_manifest_hash(dataset, routes, loan_sizes_wei, policy, cost_assumptions)?;

    let mut store = PoolStateStore::new(dataset.chain_id);
    for init in &dataset.initial_pools {
        store.initialize_pool(
            init.id.clone(),
            init.state.clone(),
            dataset.baseline_block,
            dataset.baseline_block_hash,
        )?;
    }

    let mut blocks_replayed = 0_usize;
    let mut blocks_with_gaps_or_reorgs = 0_usize;
    let mut candidates_evaluated = 0_usize;
    let mut candidates_with_gross_spread = 0_usize;
    let mut candidates_verified_profitable = 0_usize;
    let mut candidates_rejected = 0_usize;
    let mut rejection_breakdown: BTreeMap<String, usize> = BTreeMap::new();
    let mut total_hypothetical_post_tax_net_wei: i128 = 0;
    let mut records = Vec::new();

    for blk in &dataset.blocks {
        let outcome = store.apply_block_logs(
            blk.block_number,
            blk.block_hash,
            blk.parent_hash,
            blk.events.clone(),
        )?;
        blocks_replayed += 1;
        match outcome {
            BlockApplyOutcome::Applied { .. } => {}
            BlockApplyOutcome::GapDetected { .. }
            | BlockApplyOutcome::ReorgRolledBack { .. }
            | BlockApplyOutcome::AlreadyApplied { .. } => {
                blocks_with_gaps_or_reorgs += 1;
            }
        }

        let eff_gas = blk
            .base_fee_per_gas_wei
            .and_then(|bf| bf.checked_add(cost_assumptions.assumed_priority_fee_wei));
        let pre_exec_receipt = RawReceiptCostFields {
            block_number: Some(blk.block_number),
            tx_index: None,
            status: None,
            gas_used: Some(cost_assumptions.assumed_gas_units),
            effective_gas_price_wei: eff_gas,
            l1_fee_wei: None,
            l1_gas_used: None,
            l1_gas_price_wei: None,
            l1_fee_scalar: None,
        };
        let l1_est = blk.estimated_l1_fee_wei.map(|w| {
            (
                w,
                blk.estimated_l1_fee_source
                    .unwrap_or(CostSource::EstimatedGasPriceOracleCalldataOnly),
            )
        });
        let cost: TransactionCostBreakdown = reconstruct_tx_cost_from_parts(
            dataset.chain_id,
            B256::ZERO,
            &pre_exec_receipt,
            blk.base_fee_per_gas_wei,
            l1_est,
            None,
        );

        for route in routes {
            for &loan_wei in loan_sizes_wei {
                candidates_evaluated += 1;
                let cand = OpportunityCandidate {
                    chain_id: dataset.chain_id,
                    block_number: blk.block_number,
                    symbol: route.symbol.clone(),
                    borrow_token: route.borrow_token,
                    intermediate_token: route.intermediate_token,
                    loan_amount_wei: loan_wei,
                    leg1: route.leg1.clone(),
                    leg2: route.leg2.clone(),
                    flash_loan_fee_bps: route.flash_loan_fee_bps,
                    quoted_leg1_out_wei: None,
                    quoted_leg2_out_wei: None,
                };

                let leg1_res = resolve_leg_out_at_block(
                    &store,
                    blk,
                    &route.leg1,
                    route.borrow_token,
                    route.intermediate_token,
                    loan_wei,
                );

                let report = match leg1_res {
                    Ok(leg1_out) => {
                        match resolve_leg_out_at_block(
                            &store,
                            blk,
                            &route.leg2,
                            route.intermediate_token,
                            route.borrow_token,
                            leg1_out,
                        ) {
                            Ok(leg2_out) => verify_opportunity_with_evidence(
                                &cand,
                                blk.block_number,
                                &store,
                                leg1_out,
                                leg2_out,
                                &cost,
                                policy,
                            ),
                            Err(e) => {
                                // Run through verifier with 0 if pool is unavailable so PoolStateUnavailable
                                // is surfaced cleanly, or record QuoteVerificationFailed.
                                if store.usable_pool_state(&route.leg2.pool, blk.block_number).is_err() {
                                    verify_opportunity_with_evidence(
                                        &cand,
                                        blk.block_number,
                                        &store,
                                        leg1_out,
                                        0,
                                        &cost,
                                        policy,
                                    )
                                } else {
                                    let mut rep = verify_opportunity_with_evidence(
                                        &cand,
                                        blk.block_number,
                                        &store,
                                        leg1_out,
                                        0,
                                        &cost,
                                        policy,
                                    );
                                    rep.verdict = VerificationVerdict::Rejected(
                                        VerificationRejection::QuoteVerificationFailed {
                                            leg: "leg2".to_string(),
                                            detail: e.to_string(),
                                        },
                                    );
                                    rep
                                }
                            }
                        }
                    }
                    Err(e) => {
                        let mut rep = verify_opportunity_with_evidence(
                            &cand,
                            blk.block_number,
                            &store,
                            0,
                            0,
                            &cost,
                            policy,
                        );
                        if store.usable_pool_state(&route.leg1.pool, blk.block_number).is_ok() {
                            rep.verdict = VerificationVerdict::Rejected(
                                VerificationRejection::QuoteVerificationFailed {
                                    leg: "leg1".to_string(),
                                    detail: e.to_string(),
                                },
                            );
                        }
                        rep
                    }
                };

                if report.gross_profit_after_flash_wei.is_some_and(|g| g > 0) {
                    candidates_with_gross_spread += 1;
                }
                match &report.verdict {
                    VerificationVerdict::VerifiedProfitable => {
                        candidates_verified_profitable += 1;
                        if let Some(net) = report.post_tax_net_wei {
                            total_hypothetical_post_tax_net_wei =
                                total_hypothetical_post_tax_net_wei.saturating_add(net);
                        }
                    }
                    VerificationVerdict::Rejected(rej) => {
                        candidates_rejected += 1;
                        *rejection_breakdown
                            .entry(rejection_label(rej).to_string())
                            .or_insert(0) += 1;
                    }
                }

                records.push(EvaluatedCandidateRecord {
                    block_number: blk.block_number,
                    evidence_mode: EvidenceMode::HypotheticalSimulated,
                    route_symbol: route.symbol.clone(),
                    loan_amount_wei: loan_wei,
                    report,
                });
            }
        }
    }

    let end_block = dataset.blocks.last().map(|b| b.block_number).unwrap_or(dataset.baseline_block);
    Ok(HistoricalReplayReport {
        code_version: CODE_VERSION.to_string(),
        replay_manifest_hash: manifest_hash,
        chain_id: dataset.chain_id,
        baseline_block: dataset.baseline_block,
        end_block,
        evidence_mode: EvidenceMode::HypotheticalSimulated,
        blocks_replayed,
        blocks_with_gaps_or_reorgs,
        candidates_evaluated,
        candidates_with_gross_spread,
        candidates_verified_profitable,
        candidates_rejected,
        rejection_breakdown,
        total_hypothetical_post_tax_net_wei,
        records,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pool_state::{PoolEventKey, PoolEventKind};

    fn addr(b: u8) -> Address {
        Address::repeat_byte(b)
    }

    fn hash(b: u8) -> B256 {
        B256::repeat_byte(b)
    }

    fn build_two_v2_dataset(include_future_arb_block_102: bool) -> (HistoricalReplayDataset, Vec<ReplayRouteSpec>) {
        // token0 = addr(0x01) (WETH), token1 = addr(0x02) (USDC)
        let pool1 = PoolId::new(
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
        let pool2 = PoolId::new(
            8453,
            addr(0x20),
            PoolProtocol::UniswapV2,
            addr(0x01),
            addr(0x02),
            Some(30),
            None,
            None,
            None,
        )
        .unwrap();

        // Baseline block 100: both pools balanced at 1:1 (1_000_000_000_000 : 1_000_000_000_000) -> no arb
        let initial_pools = vec![
            InitialPoolSnapshot {
                id: pool1,
                state: ProtocolPoolState::UniswapV2 {
                    reserve0: 1_000_000_000_000_000_000,
                    reserve1: 1_000_000_000_000_000_000,
                    block_timestamp_last: 1,
                },
            },
            InitialPoolSnapshot {
                id: pool2,
                state: ProtocolPoolState::UniswapV2 {
                    reserve0: 1_000_000_000_000_000_000,
                    reserve1: 1_000_000_000_000_000_000,
                    block_timestamp_last: 1,
                },
            },
        ];

        // Block 101: no events -> still balanced -> NoGrossSpreadAfterFlashFee
        let mut blocks = vec![RecordedBlockData {
            block_number: 101,
            block_hash: hash(101),
            parent_hash: hash(100),
            base_fee_per_gas_wei: Some(5_000_000),
            estimated_l1_fee_wei: Some(1_000_000_000),
            estimated_l1_fee_source: Some(CostSource::EstimatedGasPriceOracleCalldataOnly),
            events: vec![],
            recorded_quotes: vec![],
        }];

        if include_future_arb_block_102 {
            // Block 102: pool2 shifts to 1:2 (0.5M : 1.5M scaled) creating a large profitable arb!
            blocks.push(RecordedBlockData {
                block_number: 102,
                block_hash: hash(102),
                parent_hash: hash(101),
                base_fee_per_gas_wei: Some(5_000_000),
                estimated_l1_fee_wei: Some(1_000_000_000),
                estimated_l1_fee_source: Some(CostSource::EstimatedGasPriceOracleCalldataOnly),
                events: vec![PoolLogEvent {
                    key: PoolEventKey {
                        block_number: 102,
                        tx_index: 0,
                        log_index: 0,
                    },
                    block_hash: hash(102),
                    pool_address: addr(0x20),
                    kind: PoolEventKind::V2Sync {
                        reserve0: 2_000_000_000_000_000_000,
                        reserve1: 500_000_000_000_000_000,
                    },
                }],
                recorded_quotes: vec![],
            });
        }

        let dataset = HistoricalReplayDataset {
            chain_id: 8453,
            baseline_block: 100,
            baseline_block_hash: hash(100),
            initial_pools,
            blocks,
        };

        let routes = vec![ReplayRouteSpec {
            symbol: "WETH/USDC".to_string(),
            borrow_token: addr(0x01),
            intermediate_token: addr(0x02),
            leg1: VerifiedSwapLeg {
                pool: addr(0x10),
                protocol: PoolProtocol::UniswapV2,
                router_or_quoter: addr(0x30),
                factory: addr(0x31),
                fee_or_tick_spacing: 0,
                stable: false,
            },
            leg2: VerifiedSwapLeg {
                pool: addr(0x20),
                protocol: PoolProtocol::UniswapV2,
                router_or_quoter: addr(0x30),
                factory: addr(0x31),
                fee_or_tick_spacing: 0,
                stable: false,
            },
            flash_loan_fee_bps: 0,
        }];

        (dataset, routes)
    }

    #[test]
    fn test_replay_is_deterministic_reproducible_and_no_lookahead_bias() {
        let (dataset_101_only, routes) = build_two_v2_dataset(false);
        let (dataset_with_102, _) = build_two_v2_dataset(true);

        let policy = VerificationPolicy {
            max_signal_age_blocks: 2,
            min_net_profit_wei: 1_000_000_000_000,
            allow_estimate_assisted_costs: true,
            min_priority_fee_per_gas_wei: None,
        };
        let cost_assumptions = ReplayCostAssumptions {
            assumed_gas_units: 200_000,
            assumed_priority_fee_wei: 10_000_000,
        };
        let loans = vec![10_000_000_000_000_000_u128]; // 0.01 ETH

        // 1. Reproducibility: running twice on identical inputs yields identical manifest hash & report
        let r_a = replay_historical_dataset(&dataset_with_102, &routes, &loans, &policy, &cost_assumptions).unwrap();
        let r_b = replay_historical_dataset(&dataset_with_102, &routes, &loans, &policy, &cost_assumptions).unwrap();
        assert_eq!(r_a, r_b);
        assert_eq!(r_a.evidence_mode, EvidenceMode::HypotheticalSimulated);
        assert_eq!(r_a.blocks_replayed, 2);
        assert_eq!(r_a.candidates_evaluated, 2);
        assert_eq!(r_a.candidates_rejected, 1);
        assert_eq!(r_a.candidates_verified_profitable, 1);
        assert_eq!(r_a.rejection_breakdown.get("NoGrossSpreadAfterFlashFee"), Some(&1));

        // 2. No look-ahead bias: block 101's evaluation in dataset_with_102 MUST be bit-for-bit
        // identical to block 101's evaluation in dataset_101_only!
        let r_101_only =
            replay_historical_dataset(&dataset_101_only, &routes, &loans, &policy, &cost_assumptions).unwrap();
        assert_eq!(r_a.records[0], r_101_only.records[0]);
    }

    #[test]
    fn test_replay_gap_marks_pools_unavailable_and_records_rejection() {
        let (mut dataset, routes) = build_two_v2_dataset(true);
        // Introduce a block gap: 101 -> 103 (missing block 102)
        dataset.blocks[1].block_number = 103;
        let policy = VerificationPolicy {
            max_signal_age_blocks: 2,
            min_net_profit_wei: 1,
            allow_estimate_assisted_costs: true,
            min_priority_fee_per_gas_wei: None,
        };
        let cost_assumptions = ReplayCostAssumptions {
            assumed_gas_units: 200_000,
            assumed_priority_fee_wei: 10_000_000,
        };
        let loans = vec![10_000_000_000_000_000_u128];

        let rep = replay_historical_dataset(&dataset, &routes, &loans, &policy, &cost_assumptions).unwrap();
        assert_eq!(rep.blocks_with_gaps_or_reorgs, 1);
        assert_eq!(rep.candidates_verified_profitable, 0);
        assert_eq!(rep.rejection_breakdown.get("PoolStateUnavailable"), Some(&1));
    }
}
