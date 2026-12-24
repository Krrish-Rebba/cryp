use crate::opportunity_verifier::{
    verify_opportunity_with_evidence, OpportunityCandidate, OpportunityVerificationReport,
    VerificationPolicy, VerificationRejection, VerificationVerdict, VerifiedSwapLeg,
};
use crate::pool_state::{
    BlockApplyOutcome, PoolId, PoolLogEvent, PoolProtocol, PoolStateStore, ProtocolPoolState,
};
use crate::tx_cost::{
    reconstruct_tx_cost_from_parts, CostCompleteness, CostSource, RawReceiptCostFields,
    TransactionCostBreakdown,
};
use alloy::primitives::{keccak256, Address, B256, U256};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const CODE_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const BUILD_GIT_SHA: &str = env!("CRYP_GIT_SHA");
pub const BUILD_GIT_DIRTY: &str = env!("CRYP_GIT_DIRTY");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRevision {
    pub package_version: String,
    pub git_sha: String,
    pub git_dirty: String,
}

impl SourceRevision {
    pub fn current() -> Self {
        Self {
            package_version: CODE_VERSION.to_string(),
            git_sha: BUILD_GIT_SHA.to_string(),
            git_dirty: BUILD_GIT_DIRTY.to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EvidenceMode {
    /// Reconstructed from historical pool state/quotes and estimated transaction costs.
    /// Must never be treated as proof of actual executed net profit.
    HypotheticalSimulated,
    /// Matched against an actual on-chain transaction receipt and block header.
    ActualObservedExecution,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FinancingFeeEvidence {
    /// Fee percentage verified from on-chain lender/vault state at this exact block.
    VerifiedOnChain { fee_bps: u128, source: String },
    /// Explicitly configured scenario assumption (e.g. Aave V3 5 bps).
    AssumedScenario { fee_bps: u128, source: String },
    /// Historical fee could not be established -> must fail closed as Incomplete.
    Unknown { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockFinancingEvidence {
    pub lender: String,
    pub block_number: u64,
    pub block_hash: B256,
    pub source_contract: Address,
    pub fee_evidence: FinancingFeeEvidence,
}

impl BlockFinancingEvidence {
    pub fn fee_bps_for_block(
        &self,
        expected_lender: &str,
        block_number: u64,
        block_hash: B256,
    ) -> std::result::Result<u128, String> {
        if self.lender != expected_lender {
            return Err(format!(
                "financing_fee lender mismatch: expected '{expected_lender}', got '{}'",
                self.lender
            ));
        }
        if self.block_number != block_number {
            return Err(format!(
                "financing_fee block_number mismatch: evidence block {} != replay block {block_number}",
                self.block_number
            ));
        }
        if self.block_hash != block_hash {
            return Err(format!(
                "financing_fee block_hash mismatch at block {block_number}: {:?} != {:?}",
                self.block_hash, block_hash
            ));
        }
        match &self.fee_evidence {
            FinancingFeeEvidence::VerifiedOnChain { fee_bps, .. }
            | FinancingFeeEvidence::AssumedScenario { fee_bps, .. } => Ok(*fee_bps),
            FinancingFeeEvidence::Unknown { reason } => Err(format!("financing_fee: {reason}")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitialPoolSnapshot {
    pub id: PoolId,
    pub state: ProtocolPoolState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum QuoteProvenanceSource {
    ExactBlockRpcQuoter,
    LocalConstantProductMath,
    SyntheticOrUnverified,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedPairQuote {
    pub chain_id: u64,
    pub block_number: u64,
    pub block_hash: B256,
    pub pool: Address,
    pub protocol: PoolProtocol,
    pub token_in: Address,
    pub token_out: Address,
    pub amount_in_wei: u128,
    pub amount_out_wei: u128,
    pub source: QuoteProvenanceSource,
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
    /// Per-block financing fee evidence verified at this exact block.
    pub financing: BlockFinancingEvidence,
    pub events: Vec<PoolLogEvent>,
    /// Exact-block quotes recorded at this specific block (validated on consumption).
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
    pub lender: String,
    pub borrow_token: Address,
    pub intermediate_token: Address,
    pub leg1: VerifiedSwapLeg,
    pub leg2: VerifiedSwapLeg,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayCostAssumptions {
    pub assumed_gas_units: u128,
    pub assumed_priority_fee_wei: u128,
    pub l1_calldata_scenario_note: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvaluatedCandidateRecord {
    pub observation_block: u64,
    pub execution_block: Option<u64>,
    pub observation_leg1_out_wei: Option<u128>,
    pub observation_leg2_out_wei: Option<u128>,
    pub evidence_mode: EvidenceMode,
    pub route_symbol: String,
    pub loan_amount_wei: u128,
    pub financing_evidence: Option<BlockFinancingEvidence>,
    pub report: OpportunityVerificationReport,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoricalReplayReport {
    pub source_revision: SourceRevision,
    pub dataset_hash: B256,
    pub replay_manifest_hash: B256,
    pub chain_id: u64,
    pub baseline_block: u64,
    pub end_block: u64,
    pub evidence_mode: EvidenceMode,
    pub execution_timing_model: String,
    pub cost_scenario_warning: String,
    pub cost_assumptions: ReplayCostAssumptions,
    pub blocks_replayed: usize,
    pub blocks_with_gaps_or_reorgs: usize,
    pub candidates_evaluated: usize,
    pub candidates_with_observation_spread: usize,
    pub candidates_with_execution_gross_spread: usize,
    pub candidates_verified_profitable: usize,
    pub candidates_rejected: usize,
    pub rejection_breakdown: BTreeMap<String, usize>,
    pub total_hypothetical_post_tax_net_wei: i128,
    pub records: Vec<EvaluatedCandidateRecord>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteResearchStats {
    pub evaluated: usize,
    pub observation_spreads: usize,
    pub spreads_persisting_to_next_block: usize,
    pub spreads_vanished_before_next_block: usize,
    pub observation_spreads_with_next_block_pool_activity: usize,
    pub verified_profitable_hypothetical: usize,
    pub total_hypothetical_post_tax_net_wei: i128,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoanSizeResearchStats {
    pub evaluated: usize,
    pub observation_spreads: usize,
    pub execution_gross_spreads: usize,
    pub verified_profitable_hypothetical: usize,
    pub total_hypothetical_post_tax_net_wei: i128,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResearchSummary {
    pub replay_manifest_hash: B256,
    pub evidence_mode: EvidenceMode,
    pub execution_timing_model: String,
    pub blocks_replayed: usize,
    pub blocks_with_gaps_or_reorgs: usize,
    pub candidates_evaluated: usize,
    pub observation_spreads: usize,
    pub spreads_persisting_to_next_block: usize,
    pub spreads_vanished_before_next_block: usize,
    pub observation_spreads_with_next_block_pool_activity: usize,
    pub verified_profitable_hypothetical: usize,
    pub total_hypothetical_post_tax_net_wei: i128,
    pub per_route: BTreeMap<String, RouteResearchStats>,
    pub per_loan_size_wei: BTreeMap<String, LoanSizeResearchStats>,
    pub rejection_breakdown: BTreeMap<String, usize>,
    pub research_verdict: String,
    pub limitations: Vec<String>,
}

/// Aggregates a `HistoricalReplayReport` and its source `HistoricalReplayDataset` + `routes` into
/// a Phase 0.8.0 empirical research summary tracking spread persistence, next-block competing pool
/// activity, and per-route / per-loan-size sensitivity.
pub fn summarize_replay_report(
    dataset: &HistoricalReplayDataset,
    routes: &[ReplayRouteSpec],
    report: &HistoricalReplayReport,
) -> Result<ResearchSummary> {
    let mut route_pools: BTreeMap<String, (Address, Address)> = BTreeMap::new();
    for r in routes {
        route_pools.insert(r.symbol.clone(), (r.leg1.pool, r.leg2.pool));
    }

    let mut block_events_by_num: BTreeMap<u64, std::collections::HashSet<Address>> = BTreeMap::new();
    for b in &dataset.blocks {
        let addrs = b.events.iter().map(|e| e.pool_address).collect();
        block_events_by_num.insert(b.block_number, addrs);
    }

    let mut per_route: BTreeMap<String, RouteResearchStats> = BTreeMap::new();
    let mut per_loan: BTreeMap<String, LoanSizeResearchStats> = BTreeMap::new();

    let mut observation_spreads = 0_usize;
    let mut spreads_persisting_to_next_block = 0_usize;
    let mut spreads_vanished_before_next_block = 0_usize;
    let mut observation_spreads_with_next_block_pool_activity = 0_usize;

    for rec in &report.records {
        let r_stats = per_route.entry(rec.route_symbol.clone()).or_default();
        let l_stats = per_loan.entry(rec.loan_amount_wei.to_string()).or_default();

        r_stats.evaluated = r_stats.evaluated.checked_add(1).context("overflow")?;
        l_stats.evaluated = l_stats.evaluated.checked_add(1).context("overflow")?;

        let had_obs_spread = rec
            .observation_leg2_out_wei
            .is_some_and(|out| out > rec.loan_amount_wei);
        let had_exec_gross = rec
            .report
            .gross_profit_after_flash_wei
            .is_some_and(|g| g > 0);
        if had_exec_gross {
            l_stats.execution_gross_spreads =
                l_stats.execution_gross_spreads.checked_add(1).context("overflow")?;
        }

        if had_obs_spread {
            observation_spreads = observation_spreads.checked_add(1).context("overflow")?;
            r_stats.observation_spreads =
                r_stats.observation_spreads.checked_add(1).context("overflow")?;
            l_stats.observation_spreads =
                l_stats.observation_spreads.checked_add(1).context("overflow")?;

            if let Some(exec_b) = rec.execution_block {
                if had_exec_gross {
                    spreads_persisting_to_next_block = spreads_persisting_to_next_block
                        .checked_add(1)
                        .context("overflow")?;
                    r_stats.spreads_persisting_to_next_block = r_stats
                        .spreads_persisting_to_next_block
                        .checked_add(1)
                        .context("overflow")?;
                } else {
                    spreads_vanished_before_next_block = spreads_vanished_before_next_block
                        .checked_add(1)
                        .context("overflow")?;
                    r_stats.spreads_vanished_before_next_block = r_stats
                        .spreads_vanished_before_next_block
                        .checked_add(1)
                        .context("overflow")?;
                }

                if let (Some((p1, p2)), Some(touched)) = (
                    route_pools.get(&rec.route_symbol),
                    block_events_by_num.get(&exec_b),
                ) {
                    if touched.contains(p1) || touched.contains(p2) {
                        observation_spreads_with_next_block_pool_activity =
                            observation_spreads_with_next_block_pool_activity
                                .checked_add(1)
                                .context("overflow")?;
                        r_stats.observation_spreads_with_next_block_pool_activity = r_stats
                            .observation_spreads_with_next_block_pool_activity
                            .checked_add(1)
                            .context("overflow")?;
                    }
                }
            }
        }

        if rec.report.verdict == VerificationVerdict::VerifiedProfitable {
            r_stats.verified_profitable_hypothetical = r_stats
                .verified_profitable_hypothetical
                .checked_add(1)
                .context("overflow")?;
            l_stats.verified_profitable_hypothetical = l_stats
                .verified_profitable_hypothetical
                .checked_add(1)
                .context("overflow")?;
            if let Some(net) = rec.report.post_tax_net_wei {
                r_stats.total_hypothetical_post_tax_net_wei = r_stats
                    .total_hypothetical_post_tax_net_wei
                    .checked_add(net)
                    .context("route post_tax_net_wei overflow")?;
                l_stats.total_hypothetical_post_tax_net_wei = l_stats
                    .total_hypothetical_post_tax_net_wei
                    .checked_add(net)
                    .context("loan post_tax_net_wei overflow")?;
            }
        }
    }

    let research_verdict = if report.candidates_verified_profitable == 0 {
        "NO_HYPOTHETICAL_NET_PROFITABLE_OPPORTUNITIES_OBSERVED".to_string()
    } else {
        "HYPOTHETICAL_NEXT_BLOCK_EDGE_OBSERVED_UNMODELLED_COMPETITION_REMAINS".to_string()
    };

    Ok(ResearchSummary {
        replay_manifest_hash: report.replay_manifest_hash,
        evidence_mode: report.evidence_mode,
        execution_timing_model: report.execution_timing_model.clone(),
        blocks_replayed: report.blocks_replayed,
        blocks_with_gaps_or_reorgs: report.blocks_with_gaps_or_reorgs,
        candidates_evaluated: report.candidates_evaluated,
        observation_spreads,
        spreads_persisting_to_next_block,
        spreads_vanished_before_next_block,
        observation_spreads_with_next_block_pool_activity,
        verified_profitable_hypothetical: report.candidates_verified_profitable,
        total_hypothetical_post_tax_net_wei: report.total_hypothetical_post_tax_net_wei,
        per_route,
        per_loan_size_wei: per_loan,
        rejection_breakdown: report.rejection_breakdown.clone(),
        research_verdict,
        limitations: vec![
            report.cost_scenario_warning.clone(),
            "Transaction inclusion probability, builder/sequencer priority auctions, and revert gas losses are not modelled.".to_string(),
        ],
    })
}

/// Computes exact Uniswap V2 constant-product output (`amountIn * (10000 - fee_bps) * rOut / (rIn * 10000 + amountIn * (10000 - fee_bps))`).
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
        bail!(
            "Token pair ({token_in:?}, {token_out:?}) does not match pool {:?}",
            pool_id.address
        );
    };
    if r_in == 0 || r_out == 0 {
        return Ok(0);
    }
    let fee_bps = pool_id.fee_bps.unwrap_or(30) as u128;
    let fee_num = 10_000_u128
        .checked_sub(fee_bps)
        .context("V2 fee_bps exceeds 10_000")?;
    let amt_in_with_fee = U256::from(amount_in) * U256::from(fee_num);
    let num = amt_in_with_fee * U256::from(r_out);
    let den = U256::from(r_in) * U256::from(10_000_u128) + amt_in_with_fee;
    if den.is_zero() {
        return Ok(0);
    }
    u128::try_from(num / den).context("V2 quote output overflows u128")
}

fn validate_recorded_quote(
    q: &RecordedPairQuote,
    store: &PoolStateStore,
    block_data: &RecordedBlockData,
    leg: &VerifiedSwapLeg,
    token_in: Address,
    token_out: Address,
    amount_in: u128,
) -> Result<()> {
    if q.chain_id != store.chain_id() {
        bail!(
            "Recorded quote chain_id {} != store chain_id {}",
            q.chain_id,
            store.chain_id()
        );
    }
    if q.block_number != block_data.block_number {
        bail!(
            "Recorded quote block_number {} != replay block {}",
            q.block_number,
            block_data.block_number
        );
    }
    if q.block_hash != block_data.block_hash {
        bail!(
            "Recorded quote block_hash {:?} != replay block_hash {:?}",
            q.block_hash,
            block_data.block_hash
        );
    }
    if q.pool != leg.pool {
        bail!(
            "Recorded quote pool {:?} != leg.pool {:?}",
            q.pool,
            leg.pool
        );
    }
    if q.protocol != leg.protocol {
        bail!(
            "Recorded quote protocol {:?} != leg.protocol {:?}",
            q.protocol,
            leg.protocol
        );
    }
    if q.token_in != token_in || q.token_out != token_out {
        bail!(
            "Recorded quote direction ({:?} -> {:?}) != ({token_in:?} -> {token_out:?})",
            q.token_in,
            q.token_out
        );
    }
    if q.amount_in_wei != amount_in {
        bail!(
            "Recorded quote amount_in {} != requested {amount_in}",
            q.amount_in_wei
        );
    }
    if q.source != QuoteProvenanceSource::ExactBlockRpcQuoter {
        bail!(
            "Unsupported or unverified recorded quote source {:?}",
            q.source
        );
    }
    let rec = store
        .usable_pool_state(&leg.pool, block_data.block_number)
        .map_err(|r| anyhow::anyhow!("Pool {:?} unavailable: {r:?}", leg.pool))?;
    if rec.id.protocol != q.protocol {
        bail!(
            "Recorded quote protocol {:?} != PoolId protocol {:?}",
            q.protocol,
            rec.id.protocol
        );
    }
    let (t0, t1) = if token_in < token_out {
        (token_in, token_out)
    } else {
        (token_out, token_in)
    };
    if rec.id.token0 != t0 || rec.id.token1 != t1 {
        bail!(
            "Recorded quote tokens ({t0:?}, {t1:?}) != PoolId tokens ({:?}, {:?})",
            rec.id.token0,
            rec.id.token1
        );
    }
    Ok(())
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
        .map_err(|r| {
            anyhow::anyhow!(
                "Pool {:?} unavailable at block {}: {r:?}",
                leg.pool,
                block_data.block_number
            )
        })?;

    if let Some(q) = block_data.recorded_quotes.iter().find(|q| {
        q.pool == leg.pool
            && q.token_in == token_in
            && q.token_out == token_out
            && q.amount_in_wei == amount_in
    }) {
        validate_recorded_quote(q, store, block_data, leg, token_in, token_out, amount_in)?;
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

fn build_block_cost(
    chain_id: u64,
    blk: &RecordedBlockData,
    cost_assumptions: &ReplayCostAssumptions,
) -> TransactionCostBreakdown {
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
    reconstruct_tx_cost_from_parts(
        chain_id,
        B256::ZERO,
        &pre_exec_receipt,
        blk.base_fee_per_gas_wei,
        l1_est,
        None,
    )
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
    source_revision: &'a SourceRevision,
    dataset_hash: B256,
    routes: &'a [ReplayRouteSpec],
    loan_sizes_wei: &'a [u128],
    policy: &'a VerificationPolicy,
    cost_assumptions: &'a ReplayCostAssumptions,
}

pub fn compute_dataset_hash(dataset: &HistoricalReplayDataset) -> Result<B256> {
    let bytes = serde_json::to_vec(dataset).context("Failed to serialize dataset")?;
    Ok(keccak256(&bytes))
}

pub fn compute_replay_manifest_hash_with_revision(
    source_revision: &SourceRevision,
    dataset: &HistoricalReplayDataset,
    routes: &[ReplayRouteSpec],
    loan_sizes_wei: &[u128],
    policy: &VerificationPolicy,
    cost_assumptions: &ReplayCostAssumptions,
) -> Result<(B256, B256)> {
    let dataset_hash = compute_dataset_hash(dataset)?;
    let payload = ReplayManifestPayload {
        source_revision,
        dataset_hash,
        routes,
        loan_sizes_wei,
        policy,
        cost_assumptions,
    };
    let bytes = serde_json::to_vec(&payload).context("Failed to serialize manifest")?;
    Ok((dataset_hash, keccak256(&bytes)))
}

pub fn compute_replay_manifest_hash(
    dataset: &HistoricalReplayDataset,
    routes: &[ReplayRouteSpec],
    loan_sizes_wei: &[u128],
    policy: &VerificationPolicy,
    cost_assumptions: &ReplayCostAssumptions,
) -> Result<B256> {
    let (_, manifest) = compute_replay_manifest_hash_with_revision(
        &SourceRevision::current(),
        dataset,
        routes,
        loan_sizes_wei,
        policy,
        cost_assumptions,
    )?;
    Ok(manifest)
}

/// Replays a recorded historical dataset using a conservative next-block execution model:
/// 1. Reconstructs observation state at block `b` (end-of-block `b` after applying `b`'s events).
/// 2. Detects candidate quotes at observation block `b`.
/// 3. Advances `PoolStateStore` to execution block `b + 1` (applying intervening events).
/// 4. Evaluates both legs, per-block financing evidence, and costs at execution block `b + 1`.
/// Never sees any block `> b + 1` when evaluating `(b -> b + 1)`.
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

    let source_revision = SourceRevision::current();
    let (dataset_hash, manifest_hash) = compute_replay_manifest_hash_with_revision(
        &source_revision,
        dataset,
        routes,
        loan_sizes_wei,
        policy,
        cost_assumptions,
    )?;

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
    let mut candidates_with_observation_spread = 0_usize;
    let mut candidates_with_execution_gross_spread = 0_usize;
    let mut candidates_verified_profitable = 0_usize;
    let mut candidates_rejected = 0_usize;
    let mut rejection_breakdown: BTreeMap<String, usize> = BTreeMap::new();
    let mut total_hypothetical_post_tax_net_wei: i128 = 0;
    let mut records = Vec::new();

    // Apply the first block (blocks[0]) to establish initial observation state.
    let first_blk = &dataset.blocks[0];
    let first_outcome = store.apply_block_logs(
        first_blk.block_number,
        first_blk.block_hash,
        first_blk.parent_hash,
        first_blk.events.clone(),
    )?;
    blocks_replayed = blocks_replayed
        .checked_add(1)
        .context("blocks_replayed overflow")?;
    if !matches!(first_outcome, BlockApplyOutcome::Applied { .. }) {
        blocks_with_gaps_or_reorgs = blocks_with_gaps_or_reorgs
            .checked_add(1)
            .context("blocks_with_gaps_or_reorgs overflow")?;
    }

    for idx in 0..dataset.blocks.len() {
        let obs_blk = &dataset.blocks[idx];

        // 1. Capture observation-time quotes from block `b` BEFORE advancing to `b + 1`.
        let mut obs_quotes: Vec<(Option<u128>, Option<u128>)> =
            Vec::with_capacity(routes.len() * loan_sizes_wei.len());
        for route in routes {
            for &loan_wei in loan_sizes_wei {
                let l1 = resolve_leg_out_at_block(
                    &store,
                    obs_blk,
                    &route.leg1,
                    route.borrow_token,
                    route.intermediate_token,
                    loan_wei,
                )
                .ok();
                let l2 = l1.and_then(|l1_out| {
                    resolve_leg_out_at_block(
                        &store,
                        obs_blk,
                        &route.leg2,
                        route.intermediate_token,
                        route.borrow_token,
                        l1_out,
                    )
                    .ok()
                });
                if l2.is_some_and(|out| out > loan_wei) {
                    candidates_with_observation_spread = candidates_with_observation_spread
                        .checked_add(1)
                        .context("candidates_with_observation_spread overflow")?;
                }
                obs_quotes.push((l1, l2));
            }
        }

        // 2. Advance store to next block `b + 1` (if present in dataset).
        let next_blk_opt = dataset.blocks.get(idx + 1);
        if let Some(exec_blk) = next_blk_opt {
            let outcome = store.apply_block_logs(
                exec_blk.block_number,
                exec_blk.block_hash,
                exec_blk.parent_hash,
                exec_blk.events.clone(),
            )?;
            blocks_replayed = blocks_replayed
                .checked_add(1)
                .context("blocks_replayed overflow")?;
            if !matches!(outcome, BlockApplyOutcome::Applied { .. }) {
                blocks_with_gaps_or_reorgs = blocks_with_gaps_or_reorgs
                    .checked_add(1)
                    .context("blocks_with_gaps_or_reorgs overflow")?;
            }
        }

        // 3. Evaluate each candidate at execution block `b + 1` (or fail closed if missing).
        let mut obs_iter = obs_quotes.into_iter();
        for route in routes {
            for &loan_wei in loan_sizes_wei {
                let (obs_l1_out, obs_l2_out) = obs_iter.next().unwrap_or((None, None));
                candidates_evaluated = candidates_evaluated
                    .checked_add(1)
                    .context("candidates_evaluated overflow")?;

                let Some(exec_blk) = next_blk_opt else {
                    let obs_cost = build_block_cost(dataset.chain_id, obs_blk, cost_assumptions);
                    let cand = OpportunityCandidate {
                        chain_id: dataset.chain_id,
                        block_number: obs_blk.block_number,
                        symbol: route.symbol.clone(),
                        borrow_token: route.borrow_token,
                        intermediate_token: route.intermediate_token,
                        loan_amount_wei: loan_wei,
                        leg1: route.leg1.clone(),
                        leg2: route.leg2.clone(),
                        flash_loan_fee_bps: 0,
                        quoted_leg1_out_wei: obs_l1_out,
                        quoted_leg2_out_wei: obs_l2_out,
                    };
                    let mut rep = verify_opportunity_with_evidence(
                        &cand,
                        obs_blk.block_number,
                        &store,
                        0,
                        0,
                        &obs_cost,
                        policy,
                    );
                    rep.flash_fee_wei = None;
                    rep.gross_profit_after_flash_wei = None;
                    rep.verdict = VerificationVerdict::Rejected(
                        VerificationRejection::QuoteVerificationFailed {
                            leg: "execution_block".to_string(),
                            detail: format!(
                                "Missing execution block {} after observation block {}",
                                obs_blk.block_number + 1,
                                obs_blk.block_number
                            ),
                        },
                    );
                    candidates_rejected = candidates_rejected
                        .checked_add(1)
                        .context("candidates_rejected overflow")?;
                    *rejection_breakdown
                        .entry("QuoteVerificationFailed".to_string())
                        .or_insert(0) += 1;
                    records.push(EvaluatedCandidateRecord {
                        observation_block: obs_blk.block_number,
                        execution_block: None,
                        observation_leg1_out_wei: obs_l1_out,
                        observation_leg2_out_wei: obs_l2_out,
                        evidence_mode: EvidenceMode::HypotheticalSimulated,
                        route_symbol: route.symbol.clone(),
                        loan_amount_wei: loan_wei,
                        financing_evidence: None,
                        report: rep,
                    });
                    continue;
                };

                let exec_cost = build_block_cost(dataset.chain_id, exec_blk, cost_assumptions);
                let flash_fee_bps_res = exec_blk.financing.fee_bps_for_block(
                    &route.lender,
                    exec_blk.block_number,
                    exec_blk.block_hash,
                );
                let (flash_fee_bps, financing_err) = match flash_fee_bps_res {
                    Ok(bps) => (bps, None),
                    Err(reason) => (0, Some(reason)),
                };

                let exec_cand = OpportunityCandidate {
                    chain_id: dataset.chain_id,
                    block_number: exec_blk.block_number,
                    symbol: route.symbol.clone(),
                    borrow_token: route.borrow_token,
                    intermediate_token: route.intermediate_token,
                    loan_amount_wei: loan_wei,
                    leg1: route.leg1.clone(),
                    leg2: route.leg2.clone(),
                    flash_loan_fee_bps: flash_fee_bps,
                    quoted_leg1_out_wei: obs_l1_out,
                    quoted_leg2_out_wei: obs_l2_out,
                };

                let report = if exec_blk.block_number != obs_blk.block_number + 1 {
                    // Non-contiguous execution block: fail closed (store already marked pools GapDetected).
                    verify_opportunity_with_evidence(
                        &exec_cand,
                        exec_blk.block_number,
                        &store,
                        0,
                        0,
                        &exec_cost,
                        policy,
                    )
                } else if let Some(reason) = financing_err {
                    let mut missing_cost = exec_cost.clone();
                    match &mut missing_cost.completeness {
                        CostCompleteness::Incomplete { missing } => missing.push(reason.clone()),
                        _ => {
                            missing_cost.completeness = CostCompleteness::Incomplete {
                                missing: vec![reason.clone()],
                            };
                        }
                    }
                    let mut rep = verify_opportunity_with_evidence(
                        &exec_cand,
                        exec_blk.block_number,
                        &store,
                        0,
                        0,
                        &missing_cost,
                        policy,
                    );
                    rep.flash_fee_wei = None;
                    rep.gross_profit_after_flash_wei = None;
                    rep.verdict = VerificationVerdict::Rejected(
                        VerificationRejection::IncompleteCostEvidence {
                            missing: match &missing_cost.completeness {
                                CostCompleteness::Incomplete { missing } => missing.clone(),
                                _ => vec![reason],
                            },
                        },
                    );
                    rep
                } else {
                    match resolve_leg_out_at_block(
                        &store,
                        exec_blk,
                        &route.leg1,
                        route.borrow_token,
                        route.intermediate_token,
                        loan_wei,
                    ) {
                        Ok(leg1_out) => match resolve_leg_out_at_block(
                            &store,
                            exec_blk,
                            &route.leg2,
                            route.intermediate_token,
                            route.borrow_token,
                            leg1_out,
                        ) {
                            Ok(leg2_out) => verify_opportunity_with_evidence(
                                &exec_cand,
                                exec_blk.block_number,
                                &store,
                                leg1_out,
                                leg2_out,
                                &exec_cost,
                                policy,
                            ),
                            Err(e) => {
                                let mut rep = verify_opportunity_with_evidence(
                                    &exec_cand,
                                    exec_blk.block_number,
                                    &store,
                                    leg1_out,
                                    0,
                                    &exec_cost,
                                    policy,
                                );
                                if store
                                    .usable_pool_state(&route.leg2.pool, exec_blk.block_number)
                                    .is_ok()
                                {
                                    rep.verdict = VerificationVerdict::Rejected(
                                        VerificationRejection::QuoteVerificationFailed {
                                            leg: "leg2".to_string(),
                                            detail: e.to_string(),
                                        },
                                    );
                                }
                                rep
                            }
                        },
                        Err(e) => {
                            let mut rep = verify_opportunity_with_evidence(
                                &exec_cand,
                                exec_blk.block_number,
                                &store,
                                0,
                                0,
                                &exec_cost,
                                policy,
                            );
                            if store
                                .usable_pool_state(&route.leg1.pool, exec_blk.block_number)
                                .is_ok()
                            {
                                rep.verdict = VerificationVerdict::Rejected(
                                    VerificationRejection::QuoteVerificationFailed {
                                        leg: "leg1".to_string(),
                                        detail: e.to_string(),
                                    },
                                );
                            }
                            rep
                        }
                    }
                };

                if report.gross_profit_after_flash_wei.is_some_and(|g| g > 0) {
                    candidates_with_execution_gross_spread = candidates_with_execution_gross_spread
                        .checked_add(1)
                        .context("candidates_with_execution_gross_spread overflow")?;
                }
                match &report.verdict {
                    VerificationVerdict::VerifiedProfitable => {
                        candidates_verified_profitable = candidates_verified_profitable
                            .checked_add(1)
                            .context("candidates_verified_profitable overflow")?;
                        if let Some(net) = report.post_tax_net_wei {
                            total_hypothetical_post_tax_net_wei =
                                total_hypothetical_post_tax_net_wei
                                    .checked_add(net)
                                    .context(
                                        "total_hypothetical_post_tax_net_wei overflowed i128",
                                    )?;
                        }
                    }
                    VerificationVerdict::Rejected(rej) => {
                        candidates_rejected = candidates_rejected
                            .checked_add(1)
                            .context("candidates_rejected overflow")?;
                        *rejection_breakdown
                            .entry(rejection_label(rej).to_string())
                            .or_insert(0) += 1;
                    }
                }

                records.push(EvaluatedCandidateRecord {
                    observation_block: obs_blk.block_number,
                    execution_block: Some(exec_blk.block_number),
                    observation_leg1_out_wei: obs_l1_out,
                    observation_leg2_out_wei: obs_l2_out,
                    evidence_mode: EvidenceMode::HypotheticalSimulated,
                    route_symbol: route.symbol.clone(),
                    loan_amount_wei: loan_wei,
                    financing_evidence: Some(exec_blk.financing.clone()),
                    report,
                });
            }
        }
    }

    let end_block = dataset
        .blocks
        .last()
        .map(|b| b.block_number)
        .unwrap_or(dataset.baseline_block);
    Ok(HistoricalReplayReport {
        source_revision,
        dataset_hash,
        replay_manifest_hash: manifest_hash,
        chain_id: dataset.chain_id,
        baseline_block: dataset.baseline_block,
        end_block,
        evidence_mode: EvidenceMode::HypotheticalSimulated,
        execution_timing_model: "ConservativeNextBlock(obs=b, exec=b+1)".to_string(),
        cost_scenario_warning: format!(
            "HYPOTHETICAL SCENARIO ONLY — {}; NOT actual observed transaction cost, inclusion guarantee, or realized profit",
            cost_assumptions.l1_calldata_scenario_note
        ),
        cost_assumptions: cost_assumptions.clone(),
        blocks_replayed,
        blocks_with_gaps_or_reorgs,
        candidates_evaluated,
        candidates_with_observation_spread,
        candidates_with_execution_gross_spread,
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

    fn default_cost_assumptions() -> ReplayCostAssumptions {
        ReplayCostAssumptions {
            assumed_gas_units: 200_000,
            assumed_priority_fee_wei: 10_000_000,
            l1_calldata_scenario_note:
                "Synthetic 452-byte 0xaa calldata L1 oracle estimate; excludes RLP envelope"
                    .to_string(),
        }
    }

    fn mk_fin(block: u64, fee_bps: u128) -> BlockFinancingEvidence {
        BlockFinancingEvidence {
            lender: "BalancerV2".to_string(),
            block_number: block,
            block_hash: hash(block as u8),
            source_contract: addr(0xBA),
            fee_evidence: FinancingFeeEvidence::VerifiedOnChain {
                fee_bps,
                source: "BalancerV2".to_string(),
            },
        }
    }

    fn build_v2_routes() -> Vec<ReplayRouteSpec> {
        vec![ReplayRouteSpec {
            symbol: "WETH/USDC".to_string(),
            lender: "BalancerV2".to_string(),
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
        }]
    }

    fn build_two_v2_initial_pools() -> Vec<InitialPoolSnapshot> {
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
        vec![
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
        ]
    }

    #[test]
    fn test_next_block_execution_and_disappearing_spread_rejected() {
        // Block 101: pool2 shifts to create a huge spread at end of block 101 (observation block).
        // Block 102: another bot already arb'd pool2 back to 1:1 before our tx could land!
        // Therefore (101 -> 102) MUST NOT be counted as executable/profitable!
        let dataset = HistoricalReplayDataset {
            chain_id: 8453,
            baseline_block: 100,
            baseline_block_hash: hash(100),
            initial_pools: build_two_v2_initial_pools(),
            blocks: vec![
                RecordedBlockData {
                    block_number: 101,
                    block_hash: hash(101),
                    parent_hash: hash(100),
                    base_fee_per_gas_wei: Some(5_000_000),
                    estimated_l1_fee_wei: Some(1_000_000_000),
                    estimated_l1_fee_source: Some(CostSource::EstimatedGasPriceOracleCalldataOnly),
                    financing: mk_fin(101, 0),
                    events: vec![PoolLogEvent {
                        key: PoolEventKey {
                            block_number: 101,
                            tx_index: 0,
                            log_index: 0,
                        },
                        block_hash: hash(101),
                        pool_address: addr(0x20),
                        kind: PoolEventKind::V2Sync {
                            reserve0: 2_000_000_000_000_000_000,
                            reserve1: 500_000_000_000_000_000,
                        },
                    }],
                    recorded_quotes: vec![],
                },
                RecordedBlockData {
                    block_number: 102,
                    block_hash: hash(102),
                    parent_hash: hash(101),
                    base_fee_per_gas_wei: Some(5_000_000),
                    estimated_l1_fee_wei: Some(1_000_000_000),
                    estimated_l1_fee_source: Some(CostSource::EstimatedGasPriceOracleCalldataOnly),
                    financing: mk_fin(102, 0),
                    events: vec![PoolLogEvent {
                        key: PoolEventKey {
                            block_number: 102,
                            tx_index: 0,
                            log_index: 0,
                        },
                        block_hash: hash(102),
                        pool_address: addr(0x20),
                        kind: PoolEventKind::V2Sync {
                            reserve0: 1_000_000_000_000_000_000,
                            reserve1: 1_000_000_000_000_000_000,
                        },
                    }],
                    recorded_quotes: vec![],
                },
            ],
        };

        let policy = VerificationPolicy {
            max_signal_age_blocks: 2,
            min_net_profit_wei: 1,
            allow_estimate_assisted_costs: true,
            min_priority_fee_per_gas_wei: None,
        };
        let rep = replay_historical_dataset(
            &dataset,
            &build_v2_routes(),
            &[10_000_000_000_000_000_u128],
            &policy,
            &default_cost_assumptions(),
        )
        .unwrap();

        // Observed spread existed at block 101, but vanished by block 102!
        assert_eq!(rep.candidates_with_observation_spread, 1);
        assert_eq!(rep.candidates_with_execution_gross_spread, 0);
        assert_eq!(rep.candidates_verified_profitable, 0);
        assert_eq!(rep.records[0].observation_block, 101);
        assert_eq!(rep.records[0].execution_block, Some(102));
        assert!(matches!(
            rep.records[0].report.verdict,
            VerificationVerdict::Rejected(VerificationRejection::NoGrossSpreadAfterFlashFee { .. })
        ));
        // Block 102 has no block 103 -> must fail closed as missing execution block
        assert_eq!(rep.records[1].observation_block, 102);
        assert_eq!(rep.records[1].execution_block, None);
        assert!(matches!(
            rep.records[1].report.verdict,
            VerificationVerdict::Rejected(VerificationRejection::QuoteVerificationFailed { .. })
        ));
    }

    #[test]
    fn test_per_block_financing_fee_change_mismatch_and_unknown_rejected() {
        // Block 101: fee = 0 bps. Block 102: fee changes to 500 bps (5%), and pool2 has arb spread.
        // Block 103: financing block_hash is tampered -> must reject as IncompleteCostEvidence.
        let mut fin_103 = mk_fin(103, 0);
        fin_103.block_hash = hash(255); // Mismatched hash!

        let dataset = HistoricalReplayDataset {
            chain_id: 8453,
            baseline_block: 100,
            baseline_block_hash: hash(100),
            initial_pools: build_two_v2_initial_pools(),
            blocks: vec![
                RecordedBlockData {
                    block_number: 101,
                    block_hash: hash(101),
                    parent_hash: hash(100),
                    base_fee_per_gas_wei: Some(5_000_000),
                    estimated_l1_fee_wei: Some(1_000_000_000),
                    estimated_l1_fee_source: Some(CostSource::EstimatedGasPriceOracleCalldataOnly),
                    financing: mk_fin(101, 0),
                    events: vec![PoolLogEvent {
                        key: PoolEventKey {
                            block_number: 101,
                            tx_index: 0,
                            log_index: 0,
                        },
                        block_hash: hash(101),
                        pool_address: addr(0x20),
                        kind: PoolEventKind::V2Sync {
                            reserve0: 2_000_000_000_000_000_000,
                            reserve1: 500_000_000_000_000_000,
                        },
                    }],
                    recorded_quotes: vec![],
                },
                RecordedBlockData {
                    block_number: 102,
                    block_hash: hash(102),
                    parent_hash: hash(101),
                    base_fee_per_gas_wei: Some(5_000_000),
                    estimated_l1_fee_wei: Some(1_000_000_000),
                    estimated_l1_fee_source: Some(CostSource::EstimatedGasPriceOracleCalldataOnly),
                    financing: mk_fin(102, 500),
                    events: vec![],
                    recorded_quotes: vec![],
                },
                RecordedBlockData {
                    block_number: 103,
                    block_hash: hash(103),
                    parent_hash: hash(102),
                    base_fee_per_gas_wei: Some(5_000_000),
                    estimated_l1_fee_wei: Some(1_000_000_000),
                    estimated_l1_fee_source: Some(CostSource::EstimatedGasPriceOracleCalldataOnly),
                    financing: fin_103,
                    events: vec![],
                    recorded_quotes: vec![],
                },
            ],
        };

        let policy = VerificationPolicy {
            max_signal_age_blocks: 2,
            min_net_profit_wei: 1,
            allow_estimate_assisted_costs: true,
            min_priority_fee_per_gas_wei: None,
        };
        let rep = replay_historical_dataset(
            &dataset,
            &build_v2_routes(),
            &[10_000_000_000_000_000_u128],
            &policy,
            &default_cost_assumptions(),
        )
        .unwrap();

        // (101 -> 102) uses block 102's 500 bps financing fee (500_000_000_000_000 wei),
        // never observation block 101's 0 bps fee!
        assert_eq!(
            rep.records[0].report.verdict,
            VerificationVerdict::VerifiedProfitable
        );
        assert_eq!(
            rep.records[0].report.flash_fee_wei,
            Some(500_000_000_000_000)
        );

        // (102 -> 103) rejects due to block 103's mismatched financing block_hash
        assert!(matches!(
            rep.records[1].report.verdict,
            VerificationVerdict::Rejected(VerificationRejection::IncompleteCostEvidence { .. })
        ));

        // Prove observation block 0 bps cannot rescue an execution block with Unknown financing
        let mut ds_obs_0_exec_unk = dataset;
        ds_obs_0_exec_unk.blocks.truncate(2);
        ds_obs_0_exec_unk.blocks[1].financing = BlockFinancingEvidence {
            lender: "BalancerV2".to_string(),
            block_number: 102,
            block_hash: hash(102),
            source_contract: addr(0xBA),
            fee_evidence: FinancingFeeEvidence::Unknown {
                reason: "historical RPC failed at 102".to_string(),
            },
        };
        let rep_unk = replay_historical_dataset(
            &ds_obs_0_exec_unk,
            &build_v2_routes(),
            &[10_000_000_000_000_000_u128],
            &policy,
            &default_cost_assumptions(),
        )
        .unwrap();
        assert_eq!(rep_unk.candidates_verified_profitable, 0);
        assert!(matches!(
            rep_unk.records[0].report.verdict,
            VerificationVerdict::Rejected(VerificationRejection::IncompleteCostEvidence { .. })
        ));
    }

    #[test]
    fn test_no_future_block_lookahead_and_reproducibility() {
        let mut ds_2blocks = HistoricalReplayDataset {
            chain_id: 8453,
            baseline_block: 100,
            baseline_block_hash: hash(100),
            initial_pools: build_two_v2_initial_pools(),
            blocks: vec![
                RecordedBlockData {
                    block_number: 101,
                    block_hash: hash(101),
                    parent_hash: hash(100),
                    base_fee_per_gas_wei: Some(5_000_000),
                    estimated_l1_fee_wei: Some(1_000_000_000),
                    estimated_l1_fee_source: Some(CostSource::EstimatedGasPriceOracleCalldataOnly),
                    financing: mk_fin(101, 0),
                    events: vec![],
                    recorded_quotes: vec![],
                },
                RecordedBlockData {
                    block_number: 102,
                    block_hash: hash(102),
                    parent_hash: hash(101),
                    base_fee_per_gas_wei: Some(5_000_000),
                    estimated_l1_fee_wei: Some(1_000_000_000),
                    estimated_l1_fee_source: Some(CostSource::EstimatedGasPriceOracleCalldataOnly),
                    financing: mk_fin(102, 0),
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
                },
            ],
        };

        let policy = VerificationPolicy {
            max_signal_age_blocks: 2,
            min_net_profit_wei: 1,
            allow_estimate_assisted_costs: true,
            min_priority_fee_per_gas_wei: None,
        };
        let routes = build_v2_routes();
        let loans = vec![10_000_000_000_000_000_u128];
        let cost = default_cost_assumptions();

        let rep_2_a =
            replay_historical_dataset(&ds_2blocks, &routes, &loans, &policy, &cost).unwrap();
        let rep_2_b =
            replay_historical_dataset(&ds_2blocks, &routes, &loans, &policy, &cost).unwrap();
        assert_eq!(rep_2_a, rep_2_b);

        // Add block 103: (101 -> 102) record must remain bit-for-bit identical!
        ds_2blocks.blocks.push(RecordedBlockData {
            block_number: 103,
            block_hash: hash(103),
            parent_hash: hash(102),
            base_fee_per_gas_wei: Some(5_000_000),
            estimated_l1_fee_wei: Some(1_000_000_000),
            estimated_l1_fee_source: Some(CostSource::EstimatedGasPriceOracleCalldataOnly),
            financing: mk_fin(103, 0),
            events: vec![],
            recorded_quotes: vec![],
        });
        let rep_3 =
            replay_historical_dataset(&ds_2blocks, &routes, &loans, &policy, &cost).unwrap();
        assert_eq!(rep_2_a.records[0], rep_3.records[0]);
    }

    #[test]
    fn test_execution_parent_hash_inconsistency_fails_closed() {
        // Even with a profitable arb spread at block 101 AND synthetic profitable quotes at 102,
        // a parent-hash mismatch (reorg) at execution block 102 MUST fail closed and NEVER
        // increment candidates_verified_profitable.
        let dataset = HistoricalReplayDataset {
            chain_id: 8453,
            baseline_block: 100,
            baseline_block_hash: hash(100),
            initial_pools: build_two_v2_initial_pools(),
            blocks: vec![
                RecordedBlockData {
                    block_number: 101,
                    block_hash: hash(101),
                    parent_hash: hash(100),
                    base_fee_per_gas_wei: Some(5_000_000),
                    estimated_l1_fee_wei: Some(1_000_000_000),
                    estimated_l1_fee_source: Some(CostSource::EstimatedGasPriceOracleCalldataOnly),
                    financing: mk_fin(101, 0),
                    events: vec![PoolLogEvent {
                        key: PoolEventKey {
                            block_number: 101,
                            tx_index: 0,
                            log_index: 0,
                        },
                        block_hash: hash(101),
                        pool_address: addr(0x20),
                        kind: PoolEventKind::V2Sync {
                            reserve0: 2_000_000_000_000_000_000,
                            reserve1: 500_000_000_000_000_000,
                        },
                    }],
                    recorded_quotes: vec![],
                },
                RecordedBlockData {
                    block_number: 102,
                    block_hash: hash(102),
                    parent_hash: hash(255), // Parent hash mismatch -> reorg/inconsistency!
                    base_fee_per_gas_wei: Some(5_000_000),
                    estimated_l1_fee_wei: Some(1_000_000_000),
                    estimated_l1_fee_source: Some(CostSource::EstimatedGasPriceOracleCalldataOnly),
                    financing: mk_fin(102, 0),
                    events: vec![],
                    recorded_quotes: vec![],
                },
            ],
        };
        let policy = VerificationPolicy {
            max_signal_age_blocks: 2,
            min_net_profit_wei: 1,
            allow_estimate_assisted_costs: true,
            min_priority_fee_per_gas_wei: None,
        };
        let rep = replay_historical_dataset(
            &dataset,
            &build_v2_routes(),
            &[10_000_000_000_000_000_u128],
            &policy,
            &default_cost_assumptions(),
        )
        .unwrap();
        assert_eq!(rep.blocks_with_gaps_or_reorgs, 1);
        assert_eq!(rep.candidates_verified_profitable, 0);
        assert!(matches!(
            rep.records[0].report.verdict,
            VerificationVerdict::Rejected(VerificationRejection::PoolStateUnavailable { .. })
        ));
    }

    #[test]
    fn test_non_contiguous_execution_block_rejected_as_not_executable() {
        // Blocks [101, 103] (missing 102): even with an arb spread at 101, (101 -> 103) is
        // non-contiguous and MUST fail closed as PoolStateUnavailable, not executable.
        let dataset = HistoricalReplayDataset {
            chain_id: 8453,
            baseline_block: 100,
            baseline_block_hash: hash(100),
            initial_pools: build_two_v2_initial_pools(),
            blocks: vec![
                RecordedBlockData {
                    block_number: 101,
                    block_hash: hash(101),
                    parent_hash: hash(100),
                    base_fee_per_gas_wei: Some(5_000_000),
                    estimated_l1_fee_wei: Some(1_000_000_000),
                    estimated_l1_fee_source: Some(CostSource::EstimatedGasPriceOracleCalldataOnly),
                    financing: mk_fin(101, 0),
                    events: vec![PoolLogEvent {
                        key: PoolEventKey {
                            block_number: 101,
                            tx_index: 0,
                            log_index: 0,
                        },
                        block_hash: hash(101),
                        pool_address: addr(0x20),
                        kind: PoolEventKind::V2Sync {
                            reserve0: 2_000_000_000_000_000_000,
                            reserve1: 500_000_000_000_000_000,
                        },
                    }],
                    recorded_quotes: vec![],
                },
                RecordedBlockData {
                    block_number: 103, // Gap: block 102 missing!
                    block_hash: hash(103),
                    parent_hash: hash(102),
                    base_fee_per_gas_wei: Some(5_000_000),
                    estimated_l1_fee_wei: Some(1_000_000_000),
                    estimated_l1_fee_source: Some(CostSource::EstimatedGasPriceOracleCalldataOnly),
                    financing: mk_fin(103, 0),
                    events: vec![],
                    recorded_quotes: vec![],
                },
            ],
        };
        let policy = VerificationPolicy {
            max_signal_age_blocks: 2,
            min_net_profit_wei: 1,
            allow_estimate_assisted_costs: true,
            min_priority_fee_per_gas_wei: None,
        };
        let rep = replay_historical_dataset(
            &dataset,
            &build_v2_routes(),
            &[10_000_000_000_000_000_u128],
            &policy,
            &default_cost_assumptions(),
        )
        .unwrap();
        assert_eq!(rep.blocks_with_gaps_or_reorgs, 1);
        assert_eq!(rep.candidates_verified_profitable, 0);
        assert!(matches!(
            rep.records[0].report.verdict,
            VerificationVerdict::Rejected(VerificationRejection::PoolStateUnavailable { .. })
        ));
        assert_eq!(rep.records[1].execution_block, None);
    }

    #[test]
    fn test_manifest_hash_changes_with_git_revision_and_assumptions() {
        let dataset = HistoricalReplayDataset {
            chain_id: 8453,
            baseline_block: 100,
            baseline_block_hash: hash(100),
            initial_pools: build_two_v2_initial_pools(),
            blocks: vec![RecordedBlockData {
                block_number: 101,
                block_hash: hash(101),
                parent_hash: hash(100),
                base_fee_per_gas_wei: Some(5_000_000),
                estimated_l1_fee_wei: Some(1_000_000_000),
                estimated_l1_fee_source: Some(CostSource::EstimatedGasPriceOracleCalldataOnly),
                financing: mk_fin(101, 0),
                events: vec![],
                recorded_quotes: vec![],
            }],
        };
        let routes = build_v2_routes();
        let policy = VerificationPolicy {
            max_signal_age_blocks: 2,
            min_net_profit_wei: 1,
            allow_estimate_assisted_costs: true,
            min_priority_fee_per_gas_wei: None,
        };
        let cost = default_cost_assumptions();
        let rev1 = SourceRevision {
            package_version: "0.1.0".to_string(),
            git_sha: "aaaa1111".to_string(),
            git_dirty: "false".to_string(),
        };
        let rev2 = SourceRevision {
            package_version: "0.1.0".to_string(),
            git_sha: "bbbb2222".to_string(),
            git_dirty: "false".to_string(),
        };
        let (_, m1) = compute_replay_manifest_hash_with_revision(
            &rev1,
            &dataset,
            &routes,
            &[10_000],
            &policy,
            &cost,
        )
        .unwrap();
        let (_, m2) = compute_replay_manifest_hash_with_revision(
            &rev2,
            &dataset,
            &routes,
            &[10_000],
            &policy,
            &cost,
        )
        .unwrap();
        assert_ne!(m1, m2);
    }

    #[test]
    fn test_replay_aggregate_overflow_fails_explicitly() {
        let huge_out = (i128::MAX as u128) - 10;
        let mk_quote = |block: u64, pool: Address, tin: Address, tout: Address, aout: u128| {
            RecordedPairQuote {
                chain_id: 8453,
                block_number: block,
                block_hash: hash(block as u8),
                pool,
                protocol: PoolProtocol::UniswapV2,
                token_in: tin,
                token_out: tout,
                amount_in_wei: 1_000,
                amount_out_wei: aout,
                source: QuoteProvenanceSource::ExactBlockRpcQuoter,
            }
        };
        let dataset = HistoricalReplayDataset {
            chain_id: 8453,
            baseline_block: 100,
            baseline_block_hash: hash(100),
            initial_pools: build_two_v2_initial_pools(),
            blocks: vec![
                RecordedBlockData {
                    block_number: 101,
                    block_hash: hash(101),
                    parent_hash: hash(100),
                    base_fee_per_gas_wei: Some(1),
                    estimated_l1_fee_wei: Some(1),
                    estimated_l1_fee_source: Some(CostSource::EstimatedGasPriceOracleCalldataOnly),
                    financing: mk_fin(101, 0),
                    events: vec![],
                    recorded_quotes: vec![],
                },
                RecordedBlockData {
                    block_number: 102,
                    block_hash: hash(102),
                    parent_hash: hash(101),
                    base_fee_per_gas_wei: Some(1),
                    estimated_l1_fee_wei: Some(1),
                    estimated_l1_fee_source: Some(CostSource::EstimatedGasPriceOracleCalldataOnly),
                    financing: mk_fin(102, 0),
                    events: vec![],
                    recorded_quotes: vec![
                        mk_quote(102, addr(0x10), addr(0x01), addr(0x02), 1_000),
                        mk_quote(102, addr(0x20), addr(0x02), addr(0x01), huge_out),
                    ],
                },
                RecordedBlockData {
                    block_number: 103,
                    block_hash: hash(103),
                    parent_hash: hash(102),
                    base_fee_per_gas_wei: Some(1),
                    estimated_l1_fee_wei: Some(1),
                    estimated_l1_fee_source: Some(CostSource::EstimatedGasPriceOracleCalldataOnly),
                    financing: mk_fin(103, 0),
                    events: vec![],
                    recorded_quotes: vec![
                        mk_quote(103, addr(0x10), addr(0x01), addr(0x02), 1_000),
                        mk_quote(103, addr(0x20), addr(0x02), addr(0x01), huge_out),
                    ],
                },
            ],
        };
        let policy = VerificationPolicy {
            max_signal_age_blocks: 2,
            min_net_profit_wei: 1,
            allow_estimate_assisted_costs: true,
            min_priority_fee_per_gas_wei: None,
        };
        let err = replay_historical_dataset(
            &dataset,
            &build_v2_routes(),
            &[1_000],
            &policy,
            &default_cost_assumptions(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("overflowed i128"));
    }

    #[test]
    fn test_research_summary_tracks_decay_competition_and_loan_size_breakdown() {
        let dataset = HistoricalReplayDataset {
            chain_id: 8453,
            baseline_block: 100,
            baseline_block_hash: hash(100),
            initial_pools: build_two_v2_initial_pools(),
            blocks: vec![
                RecordedBlockData {
                    block_number: 101,
                    block_hash: hash(101),
                    parent_hash: hash(100),
                    base_fee_per_gas_wei: Some(5_000_000),
                    estimated_l1_fee_wei: Some(1_000_000_000),
                    estimated_l1_fee_source: Some(CostSource::EstimatedGasPriceOracleCalldataOnly),
                    financing: mk_fin(101, 0),
                    events: vec![PoolLogEvent {
                        key: PoolEventKey {
                            block_number: 101,
                            tx_index: 0,
                            log_index: 0,
                        },
                        block_hash: hash(101),
                        pool_address: addr(0x20),
                        kind: PoolEventKind::V2Sync {
                            reserve0: 2_000_000_000_000_000_000,
                            reserve1: 500_000_000_000_000_000,
                        },
                    }],
                    recorded_quotes: vec![],
                },
                RecordedBlockData {
                    block_number: 102,
                    block_hash: hash(102),
                    parent_hash: hash(101),
                    base_fee_per_gas_wei: Some(5_000_000),
                    estimated_l1_fee_wei: Some(1_000_000_000),
                    estimated_l1_fee_source: Some(CostSource::EstimatedGasPriceOracleCalldataOnly),
                    financing: mk_fin(102, 0),
                    events: vec![PoolLogEvent {
                        key: PoolEventKey {
                            block_number: 102,
                            tx_index: 0,
                            log_index: 0,
                        },
                        block_hash: hash(102),
                        pool_address: addr(0x20),
                        kind: PoolEventKind::V2Sync {
                            reserve0: 1_000_000_000_000_000_000,
                            reserve1: 1_000_000_000_000_000_000,
                        },
                    }],
                    recorded_quotes: vec![],
                },
            ],
        };
        let routes = build_v2_routes();
        let policy = VerificationPolicy {
            max_signal_age_blocks: 2,
            min_net_profit_wei: 1,
            allow_estimate_assisted_costs: true,
            min_priority_fee_per_gas_wei: None,
        };
        let loans = vec![10_000_000_000_000_000_u128, 50_000_000_000_000_000_u128];
        let rep = replay_historical_dataset(
            &dataset,
            &routes,
            &loans,
            &policy,
            &default_cost_assumptions(),
        )
        .unwrap();
        let summary = summarize_replay_report(&dataset, &routes, &rep).unwrap();

        assert_eq!(summary.observation_spreads, 2);
        assert_eq!(summary.spreads_persisting_to_next_block, 0);
        assert_eq!(summary.spreads_vanished_before_next_block, 2);
        assert_eq!(summary.observation_spreads_with_next_block_pool_activity, 2);
        assert_eq!(summary.verified_profitable_hypothetical, 0);
        assert_eq!(summary.per_loan_size_wei.len(), 2);
        assert_eq!(
            summary.research_verdict,
            "NO_HYPOTHETICAL_NET_PROFITABLE_OPPORTUNITIES_OBSERVED"
        );
    }
}
