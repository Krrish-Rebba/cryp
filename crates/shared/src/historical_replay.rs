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
    /// Fee percentage verified from on-chain lender/vault state at `verified_at_block`.
    VerifiedOnChain {
        fee_bps: u128,
        verified_at_block: u64,
        source: String,
    },
    /// Explicitly configured scenario assumption (e.g. Aave V3 5 bps).
    AssumedScenario { fee_bps: u128, source: String },
    /// Historical fee could not be established -> must fail closed as Incomplete.
    Unknown { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinancingConfig {
    pub lender: String,
    pub valid_from_block: Option<u64>,
    pub valid_to_block: Option<u64>,
    pub fee_evidence: FinancingFeeEvidence,
}

impl FinancingConfig {
    pub fn fee_bps_at_block(&self, block_number: u64) -> std::result::Result<u128, String> {
        if let Some(from) = self.valid_from_block {
            if block_number < from {
                return Err(format!(
                    "financing_fee outside validity window: block {block_number} < valid_from_block {from}"
                ));
            }
        }
        if let Some(to) = self.valid_to_block {
            if block_number > to {
                return Err(format!(
                    "financing_fee outside validity window: block {block_number} > valid_to_block {to}"
                ));
            }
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
    pub events: Vec<PoolLogEvent>,
    /// Exact-block quotes recorded at this specific block (validated on consumption).
    pub recorded_quotes: Vec<RecordedPairQuote>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoricalReplayDataset {
    pub chain_id: u64,
    pub baseline_block: u64,
    pub baseline_block_hash: B256,
    pub financing: FinancingConfig,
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
    pub financing: FinancingConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayCostAssumptions {
    pub assumed_gas_units: u128,
    pub assumed_priority_fee_wei: u128,
    pub l1_calldata_scenario_note: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvaluatedCandidateRecord {
    pub block_number: u64,
    pub evidence_mode: EvidenceMode,
    pub route_symbol: String,
    pub loan_amount_wei: u128,
    pub financing: FinancingConfig,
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
    pub cost_scenario_warning: String,
    pub cost_assumptions: ReplayCostAssumptions,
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

    // Find any recorded quote matching this pool + token direction + input amount,
    // and strictly validate its full provenance & block hash before trusting it.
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
        blocks_replayed = blocks_replayed
            .checked_add(1)
            .context("blocks_replayed overflow")?;
        match outcome {
            BlockApplyOutcome::Applied { .. } => {}
            BlockApplyOutcome::GapDetected { .. }
            | BlockApplyOutcome::ReorgRolledBack { .. }
            | BlockApplyOutcome::AlreadyApplied { .. } => {
                blocks_with_gaps_or_reorgs = blocks_with_gaps_or_reorgs
                    .checked_add(1)
                    .context("blocks_with_gaps_or_reorgs overflow")?;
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
                candidates_evaluated = candidates_evaluated
                    .checked_add(1)
                    .context("candidates_evaluated overflow")?;

                // Validate financing evidence before evaluating candidate profitability.
                let (flash_fee_bps, financing_err) =
                    match route.financing.fee_bps_at_block(blk.block_number) {
                        Ok(bps) => (bps, None),
                        Err(reason) => (0, Some(reason)),
                    };

                let cand = OpportunityCandidate {
                    chain_id: dataset.chain_id,
                    block_number: blk.block_number,
                    symbol: route.symbol.clone(),
                    borrow_token: route.borrow_token,
                    intermediate_token: route.intermediate_token,
                    loan_amount_wei: loan_wei,
                    leg1: route.leg1.clone(),
                    leg2: route.leg2.clone(),
                    flash_loan_fee_bps: flash_fee_bps,
                    quoted_leg1_out_wei: None,
                    quoted_leg2_out_wei: None,
                };

                let report = if let Some(reason) = financing_err {
                    let mut missing_cost = cost.clone();
                    match &mut missing_cost.completeness {
                        CostCompleteness::Incomplete { missing } => missing.push(reason.clone()),
                        _ => {
                            missing_cost.completeness = CostCompleteness::Incomplete {
                                missing: vec![reason.clone()],
                            };
                        }
                    }
                    let mut rep = verify_opportunity_with_evidence(
                        &cand,
                        blk.block_number,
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
                        blk,
                        &route.leg1,
                        route.borrow_token,
                        route.intermediate_token,
                        loan_wei,
                    ) {
                        Ok(leg1_out) => match resolve_leg_out_at_block(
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
                                let mut rep = verify_opportunity_with_evidence(
                                    &cand,
                                    blk.block_number,
                                    &store,
                                    leg1_out,
                                    0,
                                    &cost,
                                    policy,
                                );
                                if store
                                    .usable_pool_state(&route.leg2.pool, blk.block_number)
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
                                &cand,
                                blk.block_number,
                                &store,
                                0,
                                0,
                                &cost,
                                policy,
                            );
                            if store
                                .usable_pool_state(&route.leg1.pool, blk.block_number)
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
                    candidates_with_gross_spread = candidates_with_gross_spread
                        .checked_add(1)
                        .context("candidates_with_gross_spread overflow")?;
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
                    block_number: blk.block_number,
                    evidence_mode: EvidenceMode::HypotheticalSimulated,
                    route_symbol: route.symbol.clone(),
                    loan_amount_wei: loan_wei,
                    financing: route.financing.clone(),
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
        cost_scenario_warning: format!(
            "HYPOTHETICAL SCENARIO ONLY — {}; NOT actual observed transaction cost",
            cost_assumptions.l1_calldata_scenario_note
        ),
        cost_assumptions: cost_assumptions.clone(),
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
    use crate::pool_state::{PoolEventKey, PoolEventKind, TickMapCompleteness};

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

    fn default_financing(fee_evidence: FinancingFeeEvidence) -> FinancingConfig {
        FinancingConfig {
            lender: "BalancerV2".to_string(),
            valid_from_block: Some(100),
            valid_to_block: Some(200),
            fee_evidence,
        }
    }

    fn build_two_v2_dataset(
        include_future_arb_block_102: bool,
        financing: FinancingConfig,
    ) -> (HistoricalReplayDataset, Vec<ReplayRouteSpec>) {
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
            financing: financing.clone(),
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
            financing,
        }];

        (dataset, routes)
    }

    #[test]
    fn test_replay_is_deterministic_reproducible_and_no_lookahead_bias() {
        let fin = default_financing(FinancingFeeEvidence::VerifiedOnChain {
            fee_bps: 0,
            verified_at_block: 100,
            source: "BalancerV2".to_string(),
        });
        let (dataset_101_only, routes) = build_two_v2_dataset(false, fin.clone());
        let (dataset_with_102, _) = build_two_v2_dataset(true, fin);

        let policy = VerificationPolicy {
            max_signal_age_blocks: 2,
            min_net_profit_wei: 1_000_000_000_000,
            allow_estimate_assisted_costs: true,
            min_priority_fee_per_gas_wei: None,
        };
        let cost_assumptions = default_cost_assumptions();
        let loans = vec![10_000_000_000_000_000_u128];

        let r_a = replay_historical_dataset(
            &dataset_with_102,
            &routes,
            &loans,
            &policy,
            &cost_assumptions,
        )
        .unwrap();
        let r_b = replay_historical_dataset(
            &dataset_with_102,
            &routes,
            &loans,
            &policy,
            &cost_assumptions,
        )
        .unwrap();
        assert_eq!(r_a, r_b);
        assert_ne!(r_a.source_revision.git_sha, "");
        assert_eq!(r_a.evidence_mode, EvidenceMode::HypotheticalSimulated);
        assert_eq!(r_a.blocks_replayed, 2);
        assert_eq!(r_a.candidates_evaluated, 2);
        assert_eq!(r_a.candidates_rejected, 1);
        assert_eq!(r_a.candidates_verified_profitable, 1);

        let r_101_only = replay_historical_dataset(
            &dataset_101_only,
            &routes,
            &loans,
            &policy,
            &cost_assumptions,
        )
        .unwrap();
        assert_eq!(r_a.records[0], r_101_only.records[0]);
    }

    #[test]
    fn test_nonzero_and_unknown_financing_fees() {
        let nonzero_fin = default_financing(FinancingFeeEvidence::AssumedScenario {
            fee_bps: 500, // 5% flash-loan fee
            source: "TestLender".to_string(),
        });
        let (dataset, routes) = build_two_v2_dataset(true, nonzero_fin);
        let policy = VerificationPolicy {
            max_signal_age_blocks: 2,
            min_net_profit_wei: 1,
            allow_estimate_assisted_costs: true,
            min_priority_fee_per_gas_wei: None,
        };
        let rep = replay_historical_dataset(
            &dataset,
            &routes,
            &[10_000_000_000_000_000_u128],
            &policy,
            &default_cost_assumptions(),
        )
        .unwrap();
        // Block 102 flash_fee_wei must be 5% of 0.01 ETH = 500_000_000_000_000 wei
        assert_eq!(
            rep.records[1].report.flash_fee_wei,
            Some(500_000_000_000_000)
        );

        // Unknown financing fee must fail closed as IncompleteCostEvidence, never assume 0
        let unknown_fin = default_financing(FinancingFeeEvidence::Unknown {
            reason: "vault fee call failed".to_string(),
        });
        let (ds_unk, routes_unk) = build_two_v2_dataset(true, unknown_fin);
        let rep_unk = replay_historical_dataset(
            &ds_unk,
            &routes_unk,
            &[10_000_000_000_000_000_u128],
            &policy,
            &default_cost_assumptions(),
        )
        .unwrap();
        assert_eq!(rep_unk.candidates_verified_profitable, 0);
        assert_eq!(
            rep_unk.rejection_breakdown.get("IncompleteCostEvidence"),
            Some(&2)
        );
    }

    #[test]
    fn test_recorded_quote_provenance_and_tampering_rejected() {
        let p1 = PoolId::new(
            8453,
            addr(0x10),
            PoolProtocol::UniswapV3,
            addr(0x01),
            addr(0x02),
            None,
            Some(500),
            None,
            Some(10),
        )
        .unwrap();
        let p2 = PoolId::new(
            8453,
            addr(0x20),
            PoolProtocol::AerodromeCL,
            addr(0x01),
            addr(0x02),
            None,
            None,
            None,
            Some(100),
        )
        .unwrap();
        let mk_cl = |ts: i32| ProtocolPoolState::UniswapV3 {
            sqrt_price_x96: U256::from(1000_u64),
            tick: 0,
            liquidity: 1000,
            tick_spacing: ts,
            tick_completeness: TickMapCompleteness::Complete {
                word_min: -347,
                word_max: 346,
                initialized_ticks: 0,
            },
            ticks: BTreeMap::new(),
        };
        let mk_aero = |ts: i32| ProtocolPoolState::AerodromeCL {
            sqrt_price_x96: U256::from(1000_u64),
            tick: 0,
            liquidity: 1000,
            tick_spacing: ts,
            tick_completeness: TickMapCompleteness::Complete {
                word_min: -35,
                word_max: 34,
                initialized_ticks: 0,
            },
            ticks: BTreeMap::new(),
        };
        let initial_pools = vec![
            InitialPoolSnapshot {
                id: p1,
                state: mk_cl(10),
            },
            InitialPoolSnapshot {
                id: p2,
                state: mk_aero(100),
            },
        ];

        let routes = vec![ReplayRouteSpec {
            symbol: "CL".to_string(),
            borrow_token: addr(0x01),
            intermediate_token: addr(0x02),
            leg1: VerifiedSwapLeg {
                pool: addr(0x10),
                protocol: PoolProtocol::UniswapV3,
                router_or_quoter: addr(0x30),
                factory: addr(0x31),
                fee_or_tick_spacing: 500,
                stable: false,
            },
            leg2: VerifiedSwapLeg {
                pool: addr(0x20),
                protocol: PoolProtocol::AerodromeCL,
                router_or_quoter: addr(0x40),
                factory: addr(0x41),
                fee_or_tick_spacing: 100,
                stable: false,
            },
            financing: default_financing(FinancingFeeEvidence::VerifiedOnChain {
                fee_bps: 0,
                verified_at_block: 100,
                source: "BalancerV2".to_string(),
            }),
        }];

        let policy = VerificationPolicy {
            max_signal_age_blocks: 2,
            min_net_profit_wei: 1,
            allow_estimate_assisted_costs: true,
            min_priority_fee_per_gas_wei: None,
        };

        // 1) Block hash mismatch on recorded quote
        let mut bad_hash_ds = HistoricalReplayDataset {
            chain_id: 8453,
            baseline_block: 100,
            baseline_block_hash: hash(100),
            financing: default_financing(FinancingFeeEvidence::VerifiedOnChain {
                fee_bps: 0,
                verified_at_block: 100,
                source: "BalancerV2".to_string(),
            }),
            initial_pools: initial_pools.clone(),
            blocks: vec![RecordedBlockData {
                block_number: 101,
                block_hash: hash(101),
                parent_hash: hash(100),
                base_fee_per_gas_wei: Some(5_000_000),
                estimated_l1_fee_wei: Some(1_000),
                estimated_l1_fee_source: Some(CostSource::EstimatedGasPriceOracleCalldataOnly),
                events: vec![],
                recorded_quotes: vec![RecordedPairQuote {
                    chain_id: 8453,
                    block_number: 101,
                    block_hash: hash(255), // TAMPERED!
                    pool: addr(0x10),
                    protocol: PoolProtocol::UniswapV3,
                    token_in: addr(0x01),
                    token_out: addr(0x02),
                    amount_in_wei: 1_000,
                    amount_out_wei: 2_000,
                    source: QuoteProvenanceSource::ExactBlockRpcQuoter,
                }],
            }],
        };
        let rep1 = replay_historical_dataset(
            &bad_hash_ds,
            &routes,
            &[1_000],
            &policy,
            &default_cost_assumptions(),
        )
        .unwrap();
        assert_eq!(
            rep1.rejection_breakdown.get("QuoteVerificationFailed"),
            Some(&1)
        );

        // 2) SyntheticOrUnverified quote source rejected
        bad_hash_ds.blocks[0].recorded_quotes[0].block_hash = hash(101);
        bad_hash_ds.blocks[0].recorded_quotes[0].source =
            QuoteProvenanceSource::SyntheticOrUnverified;
        let rep2 = replay_historical_dataset(
            &bad_hash_ds,
            &routes,
            &[1_000],
            &policy,
            &default_cost_assumptions(),
        )
        .unwrap();
        assert_eq!(
            rep2.rejection_breakdown.get("QuoteVerificationFailed"),
            Some(&1)
        );
    }

    #[test]
    fn test_manifest_hash_changes_with_git_revision_and_assumptions() {
        let fin = default_financing(FinancingFeeEvidence::VerifiedOnChain {
            fee_bps: 0,
            verified_at_block: 100,
            source: "BalancerV2".to_string(),
        });
        let (dataset, routes) = build_two_v2_dataset(true, fin);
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

        let mut policy2 = policy.clone();
        policy2.min_net_profit_wei = 2;
        let (_, m3) = compute_replay_manifest_hash_with_revision(
            &rev1,
            &dataset,
            &routes,
            &[10_000],
            &policy2,
            &cost,
        )
        .unwrap();
        assert_ne!(m1, m3);
    }

    #[test]
    fn test_replay_aggregate_overflow_fails_explicitly() {
        let fin = default_financing(FinancingFeeEvidence::VerifiedOnChain {
            fee_bps: 0,
            verified_at_block: 100,
            source: "BalancerV2".to_string(),
        });
        let (mut dataset, routes) = build_two_v2_dataset(false, fin);
        // Two blocks with huge profits that individually fit in i128, but whose sum overflows i128::MAX
        let huge_out = (i128::MAX as u128) - 10;
        dataset.blocks = vec![
            RecordedBlockData {
                block_number: 101,
                block_hash: hash(101),
                parent_hash: hash(100),
                base_fee_per_gas_wei: Some(1),
                estimated_l1_fee_wei: Some(1),
                estimated_l1_fee_source: Some(CostSource::EstimatedGasPriceOracleCalldataOnly),
                events: vec![],
                recorded_quotes: vec![
                    RecordedPairQuote {
                        chain_id: 8453,
                        block_number: 101,
                        block_hash: hash(101),
                        pool: addr(0x10),
                        protocol: PoolProtocol::UniswapV2,
                        token_in: addr(0x01),
                        token_out: addr(0x02),
                        amount_in_wei: 1_000,
                        amount_out_wei: 1_000,
                        source: QuoteProvenanceSource::ExactBlockRpcQuoter,
                    },
                    RecordedPairQuote {
                        chain_id: 8453,
                        block_number: 101,
                        block_hash: hash(101),
                        pool: addr(0x20),
                        protocol: PoolProtocol::UniswapV2,
                        token_in: addr(0x02),
                        token_out: addr(0x01),
                        amount_in_wei: 1_000,
                        amount_out_wei: huge_out,
                        source: QuoteProvenanceSource::ExactBlockRpcQuoter,
                    },
                ],
            },
            RecordedBlockData {
                block_number: 102,
                block_hash: hash(102),
                parent_hash: hash(101),
                base_fee_per_gas_wei: Some(1),
                estimated_l1_fee_wei: Some(1),
                estimated_l1_fee_source: Some(CostSource::EstimatedGasPriceOracleCalldataOnly),
                events: vec![],
                recorded_quotes: vec![
                    RecordedPairQuote {
                        chain_id: 8453,
                        block_number: 102,
                        block_hash: hash(102),
                        pool: addr(0x10),
                        protocol: PoolProtocol::UniswapV2,
                        token_in: addr(0x01),
                        token_out: addr(0x02),
                        amount_in_wei: 1_000,
                        amount_out_wei: 1_000,
                        source: QuoteProvenanceSource::ExactBlockRpcQuoter,
                    },
                    RecordedPairQuote {
                        chain_id: 8453,
                        block_number: 102,
                        block_hash: hash(102),
                        pool: addr(0x20),
                        protocol: PoolProtocol::UniswapV2,
                        token_in: addr(0x02),
                        token_out: addr(0x01),
                        amount_in_wei: 1_000,
                        amount_out_wei: huge_out,
                        source: QuoteProvenanceSource::ExactBlockRpcQuoter,
                    },
                ],
            },
        ];

        let policy = VerificationPolicy {
            max_signal_age_blocks: 2,
            min_net_profit_wei: 1,
            allow_estimate_assisted_costs: true,
            min_priority_fee_per_gas_wei: None,
        };
        let err = replay_historical_dataset(
            &dataset,
            &routes,
            &[1_000],
            &policy,
            &default_cost_assumptions(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("overflowed i128"));
    }

    #[test]
    fn test_replay_gap_and_parent_hash_inconsistency_mark_pools_unavailable() {
        let fin = default_financing(FinancingFeeEvidence::VerifiedOnChain {
            fee_bps: 0,
            verified_at_block: 100,
            source: "BalancerV2".to_string(),
        });
        let (mut dataset, routes) = build_two_v2_dataset(true, fin);
        dataset.blocks[1].block_number = 103;
        let policy = VerificationPolicy {
            max_signal_age_blocks: 2,
            min_net_profit_wei: 1,
            allow_estimate_assisted_costs: true,
            min_priority_fee_per_gas_wei: None,
        };

        let rep = replay_historical_dataset(
            &dataset,
            &routes,
            &[10_000_000_000_000_000_u128],
            &policy,
            &default_cost_assumptions(),
        )
        .unwrap();
        assert_eq!(rep.blocks_with_gaps_or_reorgs, 1);
        assert_eq!(rep.candidates_verified_profitable, 0);
        assert_eq!(
            rep.rejection_breakdown.get("PoolStateUnavailable"),
            Some(&1)
        );
    }
}
