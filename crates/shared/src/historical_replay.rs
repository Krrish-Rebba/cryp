use crate::opportunity_verifier::{
    verify_opportunity_with_evidence, OpportunityCandidate, OpportunityVerificationReport,
    VerificationPolicy, VerificationRejection, VerificationVerdict, VerifiedSwapLeg,
};
use crate::pool_state::{
    BlockApplyOutcome, PoolId, PoolLogEvent, PoolProtocol, PoolStateStore, ProtocolPoolState,
};
use crate::tx_cost::{
    reconstruct_tx_cost_from_parts, CostCompleteness, CostSource, RawReceiptCostFields,
    ReconstructedAmount, TransactionCostBreakdown,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum EvaluationClassification {
    VerifiedProfitableHypothetical,
    GenuineUnprofitable,
    TrailingObservationNoNextBlock,
    MissingExecutionBlock,
    UnavailablePoolState,
    FinancingEvidenceFailure,
    QuoteVerificationFailure,
    IncompleteCostEvidence,
    OtherPolicyRejection,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReferencePriceEvidence {
    pub chain_id: u64,
    pub block_number: u64,
    pub block_hash: B256,
    pub source_pool: Address,
    pub protocol: PoolProtocol,
    pub token_in: Address,
    pub token_out: Address,
    pub sample_amount_in_wei: u128,
    pub sample_amount_out_units: u128,
    pub derived_usdc_per_eth_raw: u128,
    pub independent_pool_count: usize,
    pub min_pool_rate_raw: u128,
    pub max_pool_rate_raw: u128,
    pub dispersion_bps: u64,
    pub provenance: QuoteProvenanceSource,
    pub method: String,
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
    #[serde(default)]
    pub usdc_eth_reference_price: Option<ReferencePriceEvidence>,
    pub outcome_classification: EvaluationClassification,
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
pub struct RateWithDenominator {
    pub numerator: usize,
    pub denominator: usize,
    pub missing_data_count: usize,
    pub rate_bps: Option<u64>,
}

impl RateWithDenominator {
    pub fn from_counts(numerator: usize, denominator: usize, missing_data_count: usize) -> Self {
        let rate_bps = if denominator == 0 {
            None
        } else {
            Some(((numerator as u128).saturating_mul(10_000) / (denominator as u128)) as u64)
        };
        Self {
            numerator,
            denominator,
            missing_data_count,
            rate_bps,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpreadMagnitudeStats {
    pub count: usize,
    pub min_bps: Option<u64>,
    pub p50_bps: Option<u64>,
    pub max_bps: Option<u64>,
    pub max_gross_units: Option<u128>,
}

impl SpreadMagnitudeStats {
    fn from_samples(bps_samples: &mut [u64], max_gross_units: Option<u128>) -> Self {
        if bps_samples.is_empty() {
            return Self::default();
        }
        bps_samples.sort_unstable();
        let count = bps_samples.len();
        let min_bps = Some(bps_samples[0]);
        let p50_bps = Some(bps_samples[count / 2]);
        let max_bps = Some(bps_samples[count - 1]);
        Self {
            count,
            min_bps,
            p50_bps,
            max_bps,
            max_gross_units,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteResearchStats {
    pub borrow_direction: String,
    pub evaluated: usize,
    pub trailing_without_next_block: usize,
    pub valid_next_block_evaluations: usize,
    pub missing_data_evaluations: usize,
    pub missing_execution_blocks: usize,
    pub unavailable_pool_state: usize,
    pub financing_evidence_failures: usize,
    pub quote_verification_failures: usize,
    pub genuine_unprofitable: usize,
    pub observation_spreads: usize,
    pub missing_observation_quotes: usize,
    pub observation_spread_rate: RateWithDenominator,
    pub spreads_persisting_to_next_block: usize,
    pub spreads_vanished_before_next_block: usize,
    pub observation_spreads_unevaluable_at_next_block: usize,
    pub spread_persistence_rate: RateWithDenominator,
    pub observation_spreads_with_next_block_pool_activity: usize,
    pub verified_profitable_hypothetical: usize,
    pub total_hypothetical_post_tax_net_wei: i128,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectionResearchStats {
    pub evaluated: usize,
    pub valid_next_block_evaluations: usize,
    pub missing_data_evaluations: usize,
    pub observation_spreads: usize,
    pub missing_observation_quotes: usize,
    pub observation_spread_rate: RateWithDenominator,
    pub spreads_persisting_to_next_block: usize,
    pub spreads_vanished_before_next_block: usize,
    pub observation_spreads_unevaluable_at_next_block: usize,
    pub verified_profitable_hypothetical: usize,
    pub total_hypothetical_post_tax_net_units: i128,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoanSizeResearchStats {
    pub borrow_direction: String,
    pub loan_amount_units: u128,
    pub evaluated: usize,
    pub valid_next_block_evaluations: usize,
    pub missing_data_evaluations: usize,
    pub observation_spreads: usize,
    pub execution_gross_spreads: usize,
    pub verified_profitable_hypothetical: usize,
    pub total_hypothetical_post_tax_net_wei: i128,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeWindowResearchStats {
    pub from_block: u64,
    pub to_block: u64,
    pub evaluations: usize,
    pub valid_next_block_evaluations: usize,
    pub missing_data_evaluations: usize,
    pub observation_spreads: usize,
    pub spreads_persisting_to_next_block: usize,
    pub spreads_vanished_before_next_block: usize,
    pub verified_profitable_hypothetical: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CostProvenanceSummary {
    pub actual_cost_components: Vec<String>,
    pub estimated_cost_components: Vec<String>,
    pub scenario_based_cost_components: Vec<String>,
    pub unknown_unmodelled_components: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResearchSummary {
    pub replay_manifest_hash: B256,
    pub dataset_hash: B256,
    pub evidence_mode: EvidenceMode,
    pub execution_timing_model: String,
    pub from_block: u64,
    pub to_block: u64,
    pub blocks_replayed: usize,
    pub blocks_with_gaps_or_reorgs: usize,
    pub total_evaluations: usize,
    pub candidates_evaluated: usize,
    pub trailing_observations_without_next_block: usize,
    pub observations_with_valid_next_block: usize,
    pub missing_execution_blocks: usize,
    pub unavailable_pool_state: usize,
    pub financing_evidence_failures: usize,
    pub quote_verification_failures: usize,
    pub incomplete_cost_evidence: usize,
    pub genuine_unprofitable_outcomes: usize,
    pub observation_spreads: usize,
    pub observation_spread_rate: RateWithDenominator,
    pub observation_spread_magnitude: SpreadMagnitudeStats,
    pub execution_gross_spreads: usize,
    pub execution_gross_spread_magnitude: SpreadMagnitudeStats,
    pub spreads_persisting_to_next_block: usize,
    pub spreads_vanished_before_next_block: usize,
    pub observation_spreads_unevaluable_at_next_block: usize,
    pub spread_persistence_rate: RateWithDenominator,
    pub observation_spreads_with_next_block_pool_activity: usize,
    pub verified_profitable_hypothetical: usize,
    pub total_hypothetical_post_tax_net_wei: i128,
    pub total_hypothetical_post_tax_net_by_direction: BTreeMap<String, i128>,
    pub classification_breakdown: BTreeMap<EvaluationClassification, usize>,
    pub per_route: BTreeMap<String, RouteResearchStats>,
    pub per_borrow_direction: BTreeMap<String, DirectionResearchStats>,
    pub per_loan_size_wei: BTreeMap<String, LoanSizeResearchStats>,
    pub per_time_window: Vec<TimeWindowResearchStats>,
    pub rejection_breakdown: BTreeMap<String, usize>,
    pub cost_provenance_summary: CostProvenanceSummary,
    pub research_verdict: String,
    pub limitations: Vec<String>,
}

fn token_label(addr: Address) -> String {
    let s = format!("{addr:#x}");
    if s.eq_ignore_ascii_case("0x4200000000000000000000000000000000000006") {
        "WETH".to_string()
    } else if s.eq_ignore_ascii_case("0x833589fcd6edb6e08f4c7c32d4f71b54bda02913") {
        "USDC".to_string()
    } else {
        s
    }
}

fn is_missing_or_failed_eval(class: EvaluationClassification) -> bool {
    matches!(
        class,
        EvaluationClassification::TrailingObservationNoNextBlock
            | EvaluationClassification::MissingExecutionBlock
            | EvaluationClassification::UnavailablePoolState
            | EvaluationClassification::FinancingEvidenceFailure
            | EvaluationClassification::QuoteVerificationFailure
            | EvaluationClassification::IncompleteCostEvidence
            | EvaluationClassification::OtherPolicyRejection
    )
}

/// Aggregates a `HistoricalReplayReport` and its source `HistoricalReplayDataset` + `routes` into
/// a Phase 0.8.0.1 empirical research summary with explicit denominators, missing-data separation,
/// spread magnitudes, borrow-direction splits, and time-window breakdowns.
pub fn summarize_replay_report(
    dataset: &HistoricalReplayDataset,
    routes: &[ReplayRouteSpec],
    report: &HistoricalReplayReport,
) -> Result<ResearchSummary> {
    summarize_replay_report_with_window(dataset, routes, report, 25)
}

/// Same as `summarize_replay_report`, with a configurable `window_blocks` size for time-window
/// aggregation.
pub fn summarize_replay_report_with_window(
    dataset: &HistoricalReplayDataset,
    routes: &[ReplayRouteSpec],
    report: &HistoricalReplayReport,
    window_blocks: u64,
) -> Result<ResearchSummary> {
    let window_size = window_blocks.max(1);
    let mut route_pools: BTreeMap<String, (Address, Address)> = BTreeMap::new();
    let mut route_directions: BTreeMap<String, String> = BTreeMap::new();
    for r in routes {
        route_pools.insert(r.symbol.clone(), (r.leg1.pool, r.leg2.pool));
        route_directions.insert(
            r.symbol.clone(),
            format!(
                "{}->{}",
                token_label(r.borrow_token),
                token_label(r.intermediate_token)
            ),
        );
    }

    let mut block_events_by_num: BTreeMap<u64, std::collections::HashSet<Address>> =
        BTreeMap::new();
    for b in &dataset.blocks {
        let addrs = b.events.iter().map(|e| e.pool_address).collect();
        block_events_by_num.insert(b.block_number, addrs);
    }

    let mut per_route: BTreeMap<String, RouteResearchStats> = BTreeMap::new();
    let mut per_direction: BTreeMap<String, DirectionResearchStats> = BTreeMap::new();
    let mut per_loan: BTreeMap<String, LoanSizeResearchStats> = BTreeMap::new();
    let mut per_window: BTreeMap<u64, TimeWindowResearchStats> = BTreeMap::new();
    let mut classification_breakdown: BTreeMap<EvaluationClassification, usize> = BTreeMap::new();
    let mut total_net_by_dir: BTreeMap<String, i128> = BTreeMap::new();

    let mut obs_bps_samples: Vec<u64> = Vec::new();
    let mut obs_max_gross: Option<u128> = None;
    let mut exec_bps_samples: Vec<u64> = Vec::new();
    let mut exec_max_gross: Option<u128> = None;

    let mut trailing_observations_without_next_block = 0_usize;
    let mut observations_with_valid_next_block = 0_usize;
    let mut missing_execution_blocks = 0_usize;
    let mut unavailable_pool_state = 0_usize;
    let mut financing_evidence_failures = 0_usize;
    let mut quote_verification_failures = 0_usize;
    let mut incomplete_cost_evidence = 0_usize;
    let mut genuine_unprofitable_outcomes = 0_usize;

    let mut observation_spreads = 0_usize;
    let mut missing_observation_quotes = 0_usize;
    let mut execution_gross_spreads = 0_usize;
    let mut spreads_persisting_to_next_block = 0_usize;
    let mut spreads_vanished_before_next_block = 0_usize;
    let mut observation_spreads_unevaluable_at_next_block = 0_usize;
    let mut observation_spreads_with_next_block_pool_activity = 0_usize;

    let from_block = dataset
        .blocks
        .first()
        .map(|b| b.block_number)
        .unwrap_or(report.baseline_block);
    let to_block = dataset
        .blocks
        .last()
        .map(|b| b.block_number)
        .unwrap_or(report.end_block);

    for rec in &report.records {
        let direction = route_directions
            .get(&rec.route_symbol)
            .cloned()
            .unwrap_or_else(|| "UNKNOWN".to_string());
        let borrow_tok_prefix = direction.split("->").next().unwrap_or("UNKNOWN");
        let loan_key = format!("{borrow_tok_prefix}:{}", rec.loan_amount_wei);

        let r_stats = per_route.entry(rec.route_symbol.clone()).or_default();
        r_stats.borrow_direction = direction.clone();
        let d_stats = per_direction.entry(direction.clone()).or_default();
        let l_stats = per_loan.entry(loan_key).or_default();
        l_stats.borrow_direction = direction.clone();
        l_stats.loan_amount_units = rec.loan_amount_wei;

        let w_idx = rec.observation_block.saturating_sub(from_block) / window_size;
        let w_start = from_block.saturating_add(w_idx.saturating_mul(window_size));
        let w_end = w_start.saturating_add(window_size - 1).min(to_block);
        let w_stats = per_window
            .entry(w_start)
            .or_insert_with(|| TimeWindowResearchStats {
                from_block: w_start,
                to_block: w_end,
                ..Default::default()
            });

        r_stats.evaluated = r_stats.evaluated.checked_add(1).context("overflow")?;
        d_stats.evaluated = d_stats.evaluated.checked_add(1).context("overflow")?;
        l_stats.evaluated = l_stats.evaluated.checked_add(1).context("overflow")?;
        w_stats.evaluations = w_stats.evaluations.checked_add(1).context("overflow")?;

        *classification_breakdown
            .entry(rec.outcome_classification)
            .or_insert(0) += 1;

        let has_valid_next = rec.execution_block == Some(rec.observation_block + 1);
        if has_valid_next {
            observations_with_valid_next_block += 1;
            r_stats.valid_next_block_evaluations += 1;
            d_stats.valid_next_block_evaluations += 1;
            l_stats.valid_next_block_evaluations += 1;
            w_stats.valid_next_block_evaluations += 1;
        } else {
            r_stats.missing_data_evaluations += 1;
            d_stats.missing_data_evaluations += 1;
            l_stats.missing_data_evaluations += 1;
            w_stats.missing_data_evaluations += 1;
        }

        match rec.outcome_classification {
            EvaluationClassification::TrailingObservationNoNextBlock => {
                trailing_observations_without_next_block += 1;
                r_stats.trailing_without_next_block += 1;
            }
            EvaluationClassification::MissingExecutionBlock => {
                missing_execution_blocks += 1;
                r_stats.missing_execution_blocks += 1;
            }
            EvaluationClassification::UnavailablePoolState => {
                unavailable_pool_state += 1;
                r_stats.unavailable_pool_state += 1;
                if has_valid_next {
                    r_stats.missing_data_evaluations += 1;
                    d_stats.missing_data_evaluations += 1;
                    l_stats.missing_data_evaluations += 1;
                    w_stats.missing_data_evaluations += 1;
                }
            }
            EvaluationClassification::FinancingEvidenceFailure => {
                financing_evidence_failures += 1;
                r_stats.financing_evidence_failures += 1;
                if has_valid_next {
                    r_stats.missing_data_evaluations += 1;
                    d_stats.missing_data_evaluations += 1;
                    l_stats.missing_data_evaluations += 1;
                    w_stats.missing_data_evaluations += 1;
                }
            }
            EvaluationClassification::QuoteVerificationFailure => {
                quote_verification_failures += 1;
                r_stats.quote_verification_failures += 1;
                if has_valid_next {
                    r_stats.missing_data_evaluations += 1;
                    d_stats.missing_data_evaluations += 1;
                    l_stats.missing_data_evaluations += 1;
                    w_stats.missing_data_evaluations += 1;
                }
            }
            EvaluationClassification::IncompleteCostEvidence => {
                incomplete_cost_evidence += 1;
                if has_valid_next {
                    r_stats.missing_data_evaluations += 1;
                    d_stats.missing_data_evaluations += 1;
                    l_stats.missing_data_evaluations += 1;
                    w_stats.missing_data_evaluations += 1;
                }
            }
            EvaluationClassification::GenuineUnprofitable => {
                genuine_unprofitable_outcomes += 1;
                r_stats.genuine_unprofitable += 1;
            }
            EvaluationClassification::VerifiedProfitableHypothetical
            | EvaluationClassification::OtherPolicyRejection => {}
        }

        if rec.observation_leg2_out_wei.is_none() {
            missing_observation_quotes += 1;
            r_stats.missing_observation_quotes += 1;
            d_stats.missing_observation_quotes += 1;
        }

        let obs_spread_units = rec
            .observation_leg2_out_wei
            .and_then(|out| out.checked_sub(rec.loan_amount_wei))
            .filter(|&diff| diff > 0);
        let had_obs_spread = obs_spread_units.is_some();

        if let Some(diff) = obs_spread_units {
            let bps = ((diff as u128).saturating_mul(10_000) / rec.loan_amount_wei.max(1)) as u64;
            obs_bps_samples.push(bps);
            obs_max_gross = Some(obs_max_gross.map_or(diff, |m| m.max(diff)));
        }

        let exec_gross_units = rec.report.gross_profit_after_flash_wei.filter(|&g| g > 0);
        let had_exec_gross = exec_gross_units.is_some();
        if let Some(g) = exec_gross_units {
            execution_gross_spreads += 1;
            l_stats.execution_gross_spreads += 1;
            let bps = ((g as u128).saturating_mul(10_000) / rec.loan_amount_wei.max(1)) as u64;
            exec_bps_samples.push(bps);
            exec_max_gross = Some(exec_max_gross.map_or(g, |m| m.max(g)));
        }

        if had_obs_spread {
            observation_spreads += 1;
            r_stats.observation_spreads += 1;
            d_stats.observation_spreads += 1;
            l_stats.observation_spreads += 1;
            w_stats.observation_spreads += 1;

            if !has_valid_next || is_missing_or_failed_eval(rec.outcome_classification) {
                // Never label a missing execution block or failed quote/state/financing as a vanished spread.
                observation_spreads_unevaluable_at_next_block += 1;
                r_stats.observation_spreads_unevaluable_at_next_block += 1;
                d_stats.observation_spreads_unevaluable_at_next_block += 1;
            } else if had_exec_gross {
                spreads_persisting_to_next_block += 1;
                r_stats.spreads_persisting_to_next_block += 1;
                d_stats.spreads_persisting_to_next_block += 1;
                w_stats.spreads_persisting_to_next_block += 1;
            } else {
                spreads_vanished_before_next_block += 1;
                r_stats.spreads_vanished_before_next_block += 1;
                d_stats.spreads_vanished_before_next_block += 1;
                w_stats.spreads_vanished_before_next_block += 1;
            }

            if let Some(exec_b) = rec.execution_block {
                if has_valid_next {
                    if let (Some((p1, p2)), Some(touched)) = (
                        route_pools.get(&rec.route_symbol),
                        block_events_by_num.get(&exec_b),
                    ) {
                        if touched.contains(p1) || touched.contains(p2) {
                            observation_spreads_with_next_block_pool_activity += 1;
                            r_stats.observation_spreads_with_next_block_pool_activity += 1;
                        }
                    }
                }
            }
        }

        if rec.outcome_classification == EvaluationClassification::VerifiedProfitableHypothetical {
            r_stats.verified_profitable_hypothetical += 1;
            d_stats.verified_profitable_hypothetical += 1;
            l_stats.verified_profitable_hypothetical += 1;
            w_stats.verified_profitable_hypothetical += 1;
            if let Some(net) = rec.report.post_tax_net_wei {
                r_stats.total_hypothetical_post_tax_net_wei = r_stats
                    .total_hypothetical_post_tax_net_wei
                    .checked_add(net)
                    .context("route post_tax_net_wei overflow")?;
                d_stats.total_hypothetical_post_tax_net_units = d_stats
                    .total_hypothetical_post_tax_net_units
                    .checked_add(net)
                    .context("direction post_tax_net_units overflow")?;
                l_stats.total_hypothetical_post_tax_net_wei = l_stats
                    .total_hypothetical_post_tax_net_wei
                    .checked_add(net)
                    .context("loan post_tax_net_wei overflow")?;
                let dir_net = total_net_by_dir.entry(direction.clone()).or_insert(0);
                *dir_net = dir_net
                    .checked_add(net)
                    .context("total_net_by_dir overflow")?;
            }
        }
    }

    for r_stats in per_route.values_mut() {
        let obs_denom = r_stats
            .evaluated
            .saturating_sub(r_stats.missing_observation_quotes);
        r_stats.observation_spread_rate = RateWithDenominator::from_counts(
            r_stats.observation_spreads,
            obs_denom,
            r_stats.missing_observation_quotes,
        );
        let evaluable_obs_spreads = r_stats
            .spreads_persisting_to_next_block
            .saturating_add(r_stats.spreads_vanished_before_next_block);
        r_stats.spread_persistence_rate = RateWithDenominator::from_counts(
            r_stats.spreads_persisting_to_next_block,
            evaluable_obs_spreads,
            r_stats.observation_spreads_unevaluable_at_next_block,
        );
    }

    for d_stats in per_direction.values_mut() {
        let obs_denom = d_stats
            .evaluated
            .saturating_sub(d_stats.missing_observation_quotes);
        d_stats.observation_spread_rate = RateWithDenominator::from_counts(
            d_stats.observation_spreads,
            obs_denom,
            d_stats.missing_observation_quotes,
        );
    }

    let obs_denom = report
        .candidates_evaluated
        .saturating_sub(missing_observation_quotes);
    let observation_spread_rate = RateWithDenominator::from_counts(
        observation_spreads,
        obs_denom,
        missing_observation_quotes,
    );
    let evaluable_spreads =
        spreads_persisting_to_next_block.saturating_add(spreads_vanished_before_next_block);
    let spread_persistence_rate = RateWithDenominator::from_counts(
        spreads_persisting_to_next_block,
        evaluable_spreads,
        observation_spreads_unevaluable_at_next_block,
    );

    let research_verdict = if report.candidates_verified_profitable == 0 {
        "NO_HYPOTHETICAL_NET_PROFITABLE_OPPORTUNITIES_OBSERVED".to_string()
    } else {
        "HYPOTHETICAL_NEXT_BLOCK_EDGE_OBSERVED_UNMODELLED_COMPETITION_REMAINS".to_string()
    };

    Ok(ResearchSummary {
        replay_manifest_hash: report.replay_manifest_hash,
        dataset_hash: report.dataset_hash,
        evidence_mode: report.evidence_mode,
        execution_timing_model: report.execution_timing_model.clone(),
        from_block,
        to_block,
        blocks_replayed: report.blocks_replayed,
        blocks_with_gaps_or_reorgs: report.blocks_with_gaps_or_reorgs,
        total_evaluations: report.candidates_evaluated,
        candidates_evaluated: report.candidates_evaluated,
        trailing_observations_without_next_block,
        observations_with_valid_next_block,
        missing_execution_blocks,
        unavailable_pool_state,
        financing_evidence_failures,
        quote_verification_failures,
        incomplete_cost_evidence,
        genuine_unprofitable_outcomes,
        observation_spreads,
        observation_spread_rate,
        observation_spread_magnitude: SpreadMagnitudeStats::from_samples(
            &mut obs_bps_samples,
            obs_max_gross,
        ),
        execution_gross_spreads,
        execution_gross_spread_magnitude: SpreadMagnitudeStats::from_samples(
            &mut exec_bps_samples,
            exec_max_gross,
        ),
        spreads_persisting_to_next_block,
        spreads_vanished_before_next_block,
        observation_spreads_unevaluable_at_next_block,
        spread_persistence_rate,
        observation_spreads_with_next_block_pool_activity,
        verified_profitable_hypothetical: report.candidates_verified_profitable,
        total_hypothetical_post_tax_net_wei: report.total_hypothetical_post_tax_net_wei,
        total_hypothetical_post_tax_net_by_direction: total_net_by_dir,
        classification_breakdown,
        per_route,
        per_borrow_direction: per_direction,
        per_loan_size_wei: per_loan,
        per_time_window: per_window.into_values().collect(),
        rejection_breakdown: report.rejection_breakdown.clone(),
        cost_provenance_summary: CostProvenanceSummary {
            actual_cost_components: vec![
                "Base block header base_fee_per_gas_wei".to_string(),
                "Per-block Balancer V2 ProtocolFeesCollector.getFlashLoanFeePercentage()".to_string(),
            ],
            estimated_cost_components: vec![
                "GasPriceOracle.getL1Fee(452-byte 0xaa calldata) at execution block".to_string(),
                "USDC/ETH cost conversion derived from median of fee-inclusive executable ExactBlockRpcQuoter quotes (>=2 validated pools, not an independent oracle)".to_string(),
            ],
            scenario_based_cost_components: vec![
                format!("Assumed gas units: {}", report.cost_assumptions.assumed_gas_units),
                format!("Assumed priority fee (wei): {}", report.cost_assumptions.assumed_priority_fee_wei),
                report.cost_assumptions.l1_calldata_scenario_note.clone(),
            ],
            unknown_unmodelled_components: vec![
                "Transaction inclusion probability".to_string(),
                "Builder/sequencer priority fee auctions".to_string(),
                "Adverse selection and revert gas losses".to_string(),
            ],
        },
        research_verdict,
        limitations: vec![
            report.cost_scenario_warning.clone(),
            "USDC-borrowed cost conversion uses a median of fee-inclusive executable DEX quotes (which include pool fees and trade-size effects), not an independent neutral market oracle.".to_string(),
            "Execution-block pool activity is only an observable event indicator; it neither proves searcher capture nor proves absence of competition.".to_string(),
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

fn classify_verdict(verdict: &VerificationVerdict) -> EvaluationClassification {
    match verdict {
        VerificationVerdict::VerifiedProfitable => {
            EvaluationClassification::VerifiedProfitableHypothetical
        }
        VerificationVerdict::Rejected(rej) => match rej {
            VerificationRejection::PoolStateUnavailable { .. } => {
                EvaluationClassification::UnavailablePoolState
            }
            VerificationRejection::QuoteVerificationFailed { .. }
            | VerificationRejection::PoolQuoteIdentityMismatch { .. } => {
                EvaluationClassification::QuoteVerificationFailure
            }
            VerificationRejection::IncompleteCostEvidence { .. } => {
                EvaluationClassification::IncompleteCostEvidence
            }
            VerificationRejection::NoGrossSpreadAfterFlashFee { .. }
            | VerificationRejection::UnprofitableAfterTxCost { .. }
            | VerificationRejection::BelowMinNetProfit { .. } => {
                EvaluationClassification::GenuineUnprofitable
            }
            _ => EvaluationClassification::OtherPolicyRejection,
        },
    }
}

const REF_WETH_MIN_IN_WEI: u128 = 1_000_000_000_000_000; // 0.001 WETH
const REF_WETH_MAX_IN_WEI: u128 = 100_000_000_000_000_000; // 0.10 WETH
const REF_PRICE_MAX_DIVERGENCE_BPS: u128 = 500; // 5% max cross-pool spread
const REF_PRICE_MAX_INTRA_POOL_IMPACT_BPS: u128 = 200; // 2% max intra-pool price impact
const MIN_REFERENCE_PRICE_POOLS: usize = 2;

/// Deterministically selects an execution-block USDC/ETH conversion rate from a median of
/// **fee-inclusive executable swap quotes** (`ExactBlockRpcQuoter` WETH->USDC) across at least
/// 2 independently validated pools in `store`, independent of quote ordering.
/// Note: Because these are executable DEX quotes, they include pool fees and trade-size effects
/// rather than representing an independent neutral market oracle price.
/// Rejects single-pool evidence, invalid pool identity, non-quoter provenance, intra-pool
/// price impact >200 bps, or cross-pool dispersion >500 bps.
pub fn select_execution_block_usdc_eth_reference_price(
    store: &PoolStateStore,
    exec_blk: &RecordedBlockData,
) -> std::result::Result<ReferencePriceEvidence, String> {
    let weth = "0x4200000000000000000000000000000000000006";
    let usdc = "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913";
    let chain_id = store.chain_id();

    let mut quotes_per_pool: BTreeMap<Address, Vec<(&RecordedPairQuote, u128)>> = BTreeMap::new();
    for q in &exec_blk.recorded_quotes {
        if q.chain_id != chain_id
            || q.block_number != exec_blk.block_number
            || q.block_hash != exec_blk.block_hash
            || q.source != QuoteProvenanceSource::ExactBlockRpcQuoter
            || !format!("{:#x}", q.token_in).eq_ignore_ascii_case(weth)
            || !format!("{:#x}", q.token_out).eq_ignore_ascii_case(usdc)
            || q.amount_in_wei < REF_WETH_MIN_IN_WEI
            || q.amount_in_wei > REF_WETH_MAX_IN_WEI
            || q.amount_out_wei == 0
        {
            continue;
        }
        // Validate pool identity and usability against PoolStateStore at exec_blk.
        let Ok(rec) = store.usable_pool_state(&q.pool, exec_blk.block_number) else {
            continue;
        };
        if rec.id.protocol != q.protocol {
            continue;
        }
        let t0 = format!("{:#x}", rec.id.token0);
        let t1 = format!("{:#x}", rec.id.token1);
        if !((t0.eq_ignore_ascii_case(weth) && t1.eq_ignore_ascii_case(usdc))
            || (t0.eq_ignore_ascii_case(usdc) && t1.eq_ignore_ascii_case(weth)))
        {
            continue;
        }

        let Some(scaled) =
            U256::from(q.amount_out_wei).checked_mul(U256::from(1_000_000_000_000_000_000_u128))
        else {
            continue;
        };
        let Ok(rate) = u128::try_from(scaled / U256::from(q.amount_in_wei)) else {
            continue;
        };
        if rate == 0 {
            continue;
        }
        quotes_per_pool.entry(q.pool).or_default().push((q, rate));
    }

    let mut candidates: Vec<(&RecordedPairQuote, u128)> = Vec::new();
    for (_pool, mut pool_quotes) in quotes_per_pool {
        pool_quotes.sort_by_key(|(q, rate)| (q.amount_in_wei, *rate));
        let min_pool_rate = pool_quotes.iter().map(|(_, r)| *r).min().unwrap_or(0);
        let max_pool_rate = pool_quotes.iter().map(|(_, r)| *r).max().unwrap_or(0);
        if min_pool_rate == 0 {
            continue;
        }
        let lhs = U256::from(max_pool_rate).checked_mul(U256::from(10_000_u128));
        let rhs = U256::from(min_pool_rate).checked_mul(U256::from(
            10_000_u128 + REF_PRICE_MAX_INTRA_POOL_IMPACT_BPS,
        ));
        if !matches!((lhs, rhs), (Some(l), Some(r)) if l <= r) {
            continue;
        }
        candidates.push(pool_quotes[0]);
    }

    if candidates.len() < MIN_REFERENCE_PRICE_POOLS {
        return Err(format!(
            "USDC_ETH_REFERENCE_PRICE_INSUFFICIENT_POOLS(found={},required={})",
            candidates.len(),
            MIN_REFERENCE_PRICE_POOLS
        ));
    }

    candidates.sort_by_key(|(q, rate)| (*rate, q.pool));

    let min_rate = candidates[0].1;
    let max_rate = candidates[candidates.len() - 1].1;
    let lhs = U256::from(max_rate).checked_mul(U256::from(10_000_u128));
    let rhs =
        U256::from(min_rate).checked_mul(U256::from(10_000_u128 + REF_PRICE_MAX_DIVERGENCE_BPS));
    match (lhs, rhs) {
        (Some(l), Some(r)) if l <= r => {}
        _ => {
            return Err(format!(
                "USDC_ETH_REFERENCE_PRICE_INCONSISTENT(min={min_rate},max={max_rate})"
            ));
        }
    }

    let dispersion_bps = U256::from(max_rate.saturating_sub(min_rate))
        .checked_mul(U256::from(10_000_u128))
        .and_then(|num| u64::try_from(num / U256::from(min_rate)).ok())
        .unwrap_or(u64::MAX);

    let (chosen_q, chosen_rate) = candidates[candidates.len() / 2];
    Ok(ReferencePriceEvidence {
        chain_id,
        block_number: exec_blk.block_number,
        block_hash: exec_blk.block_hash,
        source_pool: chosen_q.pool,
        protocol: chosen_q.protocol,
        token_in: chosen_q.token_in,
        token_out: chosen_q.token_out,
        sample_amount_in_wei: chosen_q.amount_in_wei,
        sample_amount_out_units: chosen_q.amount_out_wei,
        derived_usdc_per_eth_raw: chosen_rate,
        independent_pool_count: candidates.len(),
        min_pool_rate_raw: min_rate,
        max_pool_rate_raw: max_rate,
        dispersion_bps,
        provenance: chosen_q.source,
        method: format!(
            "MedianFeeInclusiveExecutableQuotes(pools={},in_range=0.001..=0.10WETH,dispersion_bps={})",
            candidates.len(),
            dispersion_bps
        ),
    })
}

fn scale_eth_wei_to_usdc_raw_ceil(eth_wei: u128, usdc_per_eth_raw: u128) -> Option<u128> {
    let denom = U256::from(1_000_000_000_000_000_000_u128);
    let num = U256::from(eth_wei).checked_mul(U256::from(usdc_per_eth_raw))?;
    if num.is_zero() {
        return Some(0);
    }
    let ceil = (num + denom - U256::from(1)) / denom;
    u128::try_from(ceil).ok()
}

fn scale_reconstructed_amount(
    amt: &ReconstructedAmount,
    usdc_per_eth_raw: u128,
) -> ReconstructedAmount {
    match amt {
        ReconstructedAmount::Actual { wei, source } => {
            if let Some(scaled) = scale_eth_wei_to_usdc_raw_ceil(*wei, usdc_per_eth_raw) {
                ReconstructedAmount::Actual {
                    wei: scaled,
                    source: *source,
                }
            } else {
                ReconstructedAmount::Unknown {
                    reason: "USDC cost scaling overflow".to_string(),
                }
            }
        }
        ReconstructedAmount::Estimated { wei, source } => {
            if let Some(scaled) = scale_eth_wei_to_usdc_raw_ceil(*wei, usdc_per_eth_raw) {
                ReconstructedAmount::Estimated {
                    wei: scaled,
                    source: *source,
                }
            } else {
                ReconstructedAmount::Unknown {
                    reason: "USDC cost scaling overflow".to_string(),
                }
            }
        }
        ReconstructedAmount::Unknown { reason } => ReconstructedAmount::Unknown {
            reason: reason.clone(),
        },
    }
}

fn resolve_cost_for_borrow_token(
    store: &PoolStateStore,
    exec_blk: &RecordedBlockData,
    borrow_token: Address,
    eth_cost: &TransactionCostBreakdown,
) -> (TransactionCostBreakdown, Option<ReferencePriceEvidence>) {
    if !format!("{borrow_token:#x}")
        .eq_ignore_ascii_case("0x833589fcd6edb6e08f4c7c32d4f71b54bda02913")
    {
        return (eth_cost.clone(), None);
    }
    let ref_ev = match select_execution_block_usdc_eth_reference_price(store, exec_blk) {
        Ok(ev) => ev,
        Err(reason) => {
            let mut missing_cost = eth_cost.clone();
            missing_cost.total_actual_only_wei = None;
            missing_cost.total_with_estimates_wei = None;
            missing_cost.completeness = CostCompleteness::Incomplete {
                missing: vec![reason],
            };
            return (missing_cost, None);
        }
    };
    let usdc_per_eth = ref_ev.derived_usdc_per_eth_raw;
    let mut converted = eth_cost.clone();
    converted.l2_execution_fee =
        scale_reconstructed_amount(&eth_cost.l2_execution_fee, usdc_per_eth);
    converted.l1_data_fee = scale_reconstructed_amount(&eth_cost.l1_data_fee, usdc_per_eth);
    converted.total_actual_only_wei = eth_cost
        .total_actual_only_wei
        .and_then(|v| scale_eth_wei_to_usdc_raw_ceil(v, usdc_per_eth));
    converted.total_with_estimates_wei = eth_cost
        .total_with_estimates_wei
        .and_then(|v| scale_eth_wei_to_usdc_raw_ceil(v, usdc_per_eth));
    if eth_cost.total_with_estimates_wei.is_some() && converted.total_with_estimates_wei.is_none() {
        converted.completeness = CostCompleteness::Incomplete {
            missing: vec!["USDC_COST_CONVERSION_OVERFLOW".to_string()],
        };
    }
    (converted, Some(ref_ev))
}

#[derive(Serialize)]
struct ReplayRouteLoansManifestPayload<'a> {
    source_revision: &'a SourceRevision,
    dataset_hash: B256,
    route_loans: &'a [(ReplayRouteSpec, Vec<u128>)],
    policy: &'a VerificationPolicy,
    cost_assumptions: &'a ReplayCostAssumptions,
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
    let route_loans: Vec<(ReplayRouteSpec, Vec<u128>)> = routes
        .iter()
        .cloned()
        .map(|r| (r, loan_sizes_wei.to_vec()))
        .collect();
    replay_historical_dataset_with_route_loans_inner(
        dataset,
        &route_loans,
        Some((routes, loan_sizes_wei)),
        policy,
        cost_assumptions,
    )
}

/// Same as `replay_historical_dataset`, but allows each route to specify its own loan-size schedule
/// (for example WETH amounts for WETH-borrowed routes and USDC raw amounts for USDC-borrowed routes).
pub fn replay_historical_dataset_with_route_loans(
    dataset: &HistoricalReplayDataset,
    route_loans: &[(ReplayRouteSpec, Vec<u128>)],
    policy: &VerificationPolicy,
    cost_assumptions: &ReplayCostAssumptions,
) -> Result<HistoricalReplayReport> {
    replay_historical_dataset_with_route_loans_inner(
        dataset,
        route_loans,
        None,
        policy,
        cost_assumptions,
    )
}

fn replay_historical_dataset_with_route_loans_inner(
    dataset: &HistoricalReplayDataset,
    route_loans: &[(ReplayRouteSpec, Vec<u128>)],
    legacy_manifest_inputs: Option<(&[ReplayRouteSpec], &[u128])>,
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
    let (dataset_hash, manifest_hash) =
        if let Some((routes, loan_sizes_wei)) = legacy_manifest_inputs {
            compute_replay_manifest_hash_with_revision(
                &source_revision,
                dataset,
                routes,
                loan_sizes_wei,
                policy,
                cost_assumptions,
            )?
        } else {
            let ds_hash = compute_dataset_hash(dataset)?;
            let payload = ReplayRouteLoansManifestPayload {
                source_revision: &source_revision,
                dataset_hash: ds_hash,
                route_loans,
                policy,
                cost_assumptions,
            };
            let bytes = serde_json::to_vec(&payload).context("Failed to serialize manifest")?;
            (ds_hash, keccak256(&bytes))
        };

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

    let total_route_loans: usize = route_loans.iter().map(|(_, loans)| loans.len()).sum();

    for idx in 0..dataset.blocks.len() {
        let obs_blk = &dataset.blocks[idx];

        // 1. Capture observation-time quotes from block `b` BEFORE advancing to `b + 1`.
        let mut obs_quotes: Vec<(Option<u128>, Option<u128>)> =
            Vec::with_capacity(total_route_loans);
        for (route, loans) in route_loans {
            for &loan_wei in loans {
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
        for (route, loans) in route_loans {
            for &loan_wei in loans {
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
                    let is_trailing = idx + 1 == dataset.blocks.len();
                    let outcome_classification = if is_trailing {
                        EvaluationClassification::TrailingObservationNoNextBlock
                    } else {
                        EvaluationClassification::MissingExecutionBlock
                    };
                    let breakdown_key = if is_trailing {
                        "TrailingObservationNoNextBlock"
                    } else {
                        "MissingExecutionBlock"
                    };
                    candidates_rejected = candidates_rejected
                        .checked_add(1)
                        .context("candidates_rejected overflow")?;
                    *rejection_breakdown
                        .entry(breakdown_key.to_string())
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
                        usdc_eth_reference_price: None,
                        outcome_classification,
                        report: rep,
                    });
                    continue;
                };

                let base_exec_cost = build_block_cost(dataset.chain_id, exec_blk, cost_assumptions);
                let (exec_cost, usdc_eth_reference_price) = resolve_cost_for_borrow_token(
                    &store,
                    exec_blk,
                    route.borrow_token,
                    &base_exec_cost,
                );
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

                let is_gap_block = exec_blk.block_number != obs_blk.block_number + 1;
                let is_financing_err = !is_gap_block && financing_err.is_some();

                let report = if is_gap_block {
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
                let outcome_classification = if is_gap_block {
                    EvaluationClassification::MissingExecutionBlock
                } else if is_financing_err {
                    EvaluationClassification::FinancingEvidenceFailure
                } else {
                    classify_verdict(&report.verdict)
                };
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
                        let label = if is_gap_block {
                            "MissingExecutionBlock"
                        } else if is_financing_err {
                            "FinancingEvidenceFailure"
                        } else {
                            rejection_label(rej)
                        };
                        *rejection_breakdown.entry(label.to_string()).or_insert(0) += 1;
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
                    usdc_eth_reference_price,
                    outcome_classification,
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

    #[test]
    fn test_evaluation_classifications_and_missing_block_never_labeled_vanished() {
        // 101 has an observation spread; 102 is missing (gap 101 -> 103); 103 is trailing.
        // Verify:
        // - 101->103 is MissingExecutionBlock (never QuoteVerificationFailure and never spreads_vanished_before_next_block)
        // - 103->None is TrailingObservationNoNextBlock
        // - 104->105 with Unknown financing is FinancingEvidenceFailure
        let dataset_gap = HistoricalReplayDataset {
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
                    block_number: 103,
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
        let routes = build_v2_routes();
        let policy = VerificationPolicy {
            max_signal_age_blocks: 2,
            min_net_profit_wei: 1,
            allow_estimate_assisted_costs: true,
            min_priority_fee_per_gas_wei: None,
        };
        let loans = vec![10_000_000_000_000_000_u128];
        let rep = replay_historical_dataset(
            &dataset_gap,
            &routes,
            &loans,
            &policy,
            &default_cost_assumptions(),
        )
        .unwrap();
        let summary = summarize_replay_report(&dataset_gap, &routes, &rep).unwrap();

        assert_eq!(summary.total_evaluations, 2);
        assert_eq!(summary.observations_with_valid_next_block, 0);
        assert_eq!(summary.missing_execution_blocks, 1);
        assert_eq!(summary.trailing_observations_without_next_block, 1);
        assert_eq!(summary.quote_verification_failures, 0);
        assert_eq!(summary.observation_spreads, 1);
        assert_eq!(summary.spreads_vanished_before_next_block, 0);
        assert_eq!(summary.observation_spreads_unevaluable_at_next_block, 1);
        assert_eq!(summary.spread_persistence_rate.denominator, 0);
        assert_eq!(summary.spread_persistence_rate.missing_data_count, 1);
        assert_eq!(summary.spread_persistence_rate.rate_bps, None);

        // Now test FinancingEvidenceFailure, UnavailablePoolState, QuoteVerificationFailure, and GenuineUnprofitable
        let mut fin_unknown = mk_fin(102, 0);
        fin_unknown.fee_evidence = FinancingFeeEvidence::Unknown {
            reason: "rpc down".to_string(),
        };
        let dataset_fin = HistoricalReplayDataset {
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
                    financing: fin_unknown,
                    events: vec![],
                    recorded_quotes: vec![],
                },
            ],
        };
        let rep_fin = replay_historical_dataset(
            &dataset_fin,
            &routes,
            &loans,
            &policy,
            &default_cost_assumptions(),
        )
        .unwrap();
        let sum_fin = summarize_replay_report(&dataset_fin, &routes, &rep_fin).unwrap();
        assert_eq!(sum_fin.financing_evidence_failures, 1);
        assert_eq!(sum_fin.trailing_observations_without_next_block, 1);
        assert_eq!(
            rep_fin.rejection_breakdown.get("FinancingEvidenceFailure"),
            Some(&1)
        );
    }

    #[test]
    fn test_usdc_borrow_direction_and_per_window_breakdown() {
        use std::str::FromStr;
        let weth = Address::from_str("0x4200000000000000000000000000000000000006").unwrap();
        let usdc = Address::from_str("0x833589fcd6edb6e08f4c7c32d4f71b54bda02913").unwrap();
        let p1 = addr(0x31);
        let p2 = addr(0x32);
        let initial_pools = vec![
            InitialPoolSnapshot {
                id: PoolId::new(
                    8453,
                    p1,
                    PoolProtocol::UniswapV2,
                    weth,
                    usdc,
                    Some(30),
                    None,
                    None,
                    None,
                )
                .unwrap(),
                state: ProtocolPoolState::UniswapV2 {
                    reserve0: 100_000_000_000_000_000_000, // 100 WETH
                    reserve1: 300_000_000_000,             // 300,000 USDC
                    block_timestamp_last: 1,
                },
            },
            InitialPoolSnapshot {
                id: PoolId::new(
                    8453,
                    p2,
                    PoolProtocol::UniswapV2,
                    weth,
                    usdc,
                    Some(30),
                    None,
                    None,
                    None,
                )
                .unwrap(),
                state: ProtocolPoolState::UniswapV2 {
                    reserve0: 100_000_000_000_000_000_000,
                    reserve1: 300_000_000_000,
                    block_timestamp_last: 1,
                },
            },
        ];
        let dataset = HistoricalReplayDataset {
            chain_id: 8453,
            baseline_block: 100,
            baseline_block_hash: hash(100),
            initial_pools,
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
                    recorded_quotes: vec![
                        RecordedPairQuote {
                            chain_id: 8453,
                            block_number: 101,
                            block_hash: hash(101),
                            pool: p1,
                            protocol: PoolProtocol::UniswapV2,
                            token_in: weth,
                            token_out: usdc,
                            amount_in_wei: 10_000_000_000_000_000,
                            amount_out_wei: 30_000_000,
                            source: QuoteProvenanceSource::ExactBlockRpcQuoter,
                        },
                        RecordedPairQuote {
                            chain_id: 8453,
                            block_number: 101,
                            block_hash: hash(101),
                            pool: p2,
                            protocol: PoolProtocol::UniswapV2,
                            token_in: weth,
                            token_out: usdc,
                            amount_in_wei: 10_000_000_000_000_000,
                            amount_out_wei: 30_000_000,
                            source: QuoteProvenanceSource::ExactBlockRpcQuoter,
                        },
                    ],
                },
                RecordedBlockData {
                    block_number: 102,
                    block_hash: hash(102),
                    parent_hash: hash(101),
                    base_fee_per_gas_wei: Some(5_000_000),
                    estimated_l1_fee_wei: Some(1_000_000_000),
                    estimated_l1_fee_source: Some(CostSource::EstimatedGasPriceOracleCalldataOnly),
                    financing: mk_fin(102, 0),
                    events: vec![],
                    recorded_quotes: vec![
                        RecordedPairQuote {
                            chain_id: 8453,
                            block_number: 102,
                            block_hash: hash(102),
                            pool: p1,
                            protocol: PoolProtocol::UniswapV2,
                            token_in: weth,
                            token_out: usdc,
                            amount_in_wei: 10_000_000_000_000_000,
                            amount_out_wei: 30_000_000,
                            source: QuoteProvenanceSource::ExactBlockRpcQuoter,
                        },
                        RecordedPairQuote {
                            chain_id: 8453,
                            block_number: 102,
                            block_hash: hash(102),
                            pool: p2,
                            protocol: PoolProtocol::UniswapV2,
                            token_in: weth,
                            token_out: usdc,
                            amount_in_wei: 10_000_000_000_000_000,
                            amount_out_wei: 30_000_000,
                            source: QuoteProvenanceSource::ExactBlockRpcQuoter,
                        },
                    ],
                },
                RecordedBlockData {
                    block_number: 103,
                    block_hash: hash(103),
                    parent_hash: hash(102),
                    base_fee_per_gas_wei: Some(5_000_000),
                    estimated_l1_fee_wei: Some(1_000_000_000),
                    estimated_l1_fee_source: Some(CostSource::EstimatedGasPriceOracleCalldataOnly),
                    financing: mk_fin(103, 0),
                    events: vec![],
                    recorded_quotes: vec![
                        RecordedPairQuote {
                            chain_id: 8453,
                            block_number: 103,
                            block_hash: hash(103),
                            pool: p1,
                            protocol: PoolProtocol::UniswapV2,
                            token_in: weth,
                            token_out: usdc,
                            amount_in_wei: 10_000_000_000_000_000,
                            amount_out_wei: 30_000_000,
                            source: QuoteProvenanceSource::ExactBlockRpcQuoter,
                        },
                        RecordedPairQuote {
                            chain_id: 8453,
                            block_number: 103,
                            block_hash: hash(103),
                            pool: p2,
                            protocol: PoolProtocol::UniswapV2,
                            token_in: weth,
                            token_out: usdc,
                            amount_in_wei: 10_000_000_000_000_000,
                            amount_out_wei: 30_000_000,
                            source: QuoteProvenanceSource::ExactBlockRpcQuoter,
                        },
                    ],
                },
            ],
        };
        let route_weth = ReplayRouteSpec {
            symbol: "WETH->USDC (P1->P2)".to_string(),
            lender: "BalancerV2".to_string(),
            borrow_token: weth,
            intermediate_token: usdc,
            leg1: VerifiedSwapLeg {
                pool: p1,
                protocol: PoolProtocol::UniswapV2,
                router_or_quoter: addr(0x03),
                factory: addr(0x04),
                fee_or_tick_spacing: 0,
                stable: false,
            },
            leg2: VerifiedSwapLeg {
                pool: p2,
                protocol: PoolProtocol::UniswapV2,
                router_or_quoter: addr(0x03),
                factory: addr(0x04),
                fee_or_tick_spacing: 0,
                stable: false,
            },
        };
        let route_usdc = ReplayRouteSpec {
            symbol: "USDC->WETH (P1->P2)".to_string(),
            lender: "BalancerV2".to_string(),
            borrow_token: usdc,
            intermediate_token: weth,
            leg1: route_weth.leg1.clone(),
            leg2: route_weth.leg2.clone(),
        };
        let route_loans = vec![
            (route_weth.clone(), vec![10_000_000_000_000_000_u128]),
            (route_usdc.clone(), vec![100_000_000_u128]),
        ];
        let routes = vec![route_weth, route_usdc];
        let policy = VerificationPolicy {
            max_signal_age_blocks: 2,
            min_net_profit_wei: 1,
            allow_estimate_assisted_costs: true,
            min_priority_fee_per_gas_wei: None,
        };
        let rep = replay_historical_dataset_with_route_loans(
            &dataset,
            &route_loans,
            &policy,
            &default_cost_assumptions(),
        )
        .unwrap();
        let summary = summarize_replay_report_with_window(&dataset, &routes, &rep, 2).unwrap();

        assert_eq!(summary.total_evaluations, 6);
        assert_eq!(summary.observations_with_valid_next_block, 4);
        assert_eq!(summary.trailing_observations_without_next_block, 2);
        assert_eq!(summary.genuine_unprofitable_outcomes, 4);
        assert!(summary.per_borrow_direction.contains_key("WETH->USDC"));
        assert!(summary.per_borrow_direction.contains_key("USDC->WETH"));
        assert!(summary
            .per_loan_size_wei
            .contains_key("WETH:10000000000000000"));
        assert!(summary.per_loan_size_wei.contains_key("USDC:100000000"));
        assert_eq!(summary.per_time_window.len(), 2);
    }

    #[test]
    fn test_usdc_reference_price_order_independence_invalid_and_rounding() {
        use std::str::FromStr;
        let weth = Address::from_str("0x4200000000000000000000000000000000000006").unwrap();
        let usdc = Address::from_str("0x833589fcd6edb6e08f4c7c32d4f71b54bda02913").unwrap();
        let p_a = addr(0x41);
        let p_b = addr(0x42);
        let p_c = addr(0x43);
        let p_uninit = addr(0x44);

        let mut store = PoolStateStore::new(8453);
        for (p, proto) in [
            (p_a, PoolProtocol::UniswapV3),
            (p_b, PoolProtocol::AerodromeCL),
            (p_c, PoolProtocol::UniswapV2),
        ] {
            let id = match proto {
                PoolProtocol::UniswapV2 => {
                    PoolId::new(8453, p, proto, weth, usdc, Some(30), None, None, None).unwrap()
                }
                PoolProtocol::UniswapV3 => {
                    PoolId::new(8453, p, proto, weth, usdc, None, Some(500), None, Some(10))
                        .unwrap()
                }
                PoolProtocol::AerodromeCL => {
                    PoolId::new(8453, p, proto, weth, usdc, None, None, None, Some(100)).unwrap()
                }
                _ => unreachable!(),
            };
            let st = match proto {
                PoolProtocol::UniswapV2 => ProtocolPoolState::UniswapV2 {
                    reserve0: 100_000_000_000_000_000_000,
                    reserve1: 300_000_000_000,
                    block_timestamp_last: 1,
                },
                PoolProtocol::UniswapV3 => ProtocolPoolState::UniswapV3 {
                    sqrt_price_x96: U256::from(1_u128 << 96),
                    tick: 0,
                    liquidity: 1_000_000,
                    tick_completeness: crate::pool_state::TickMapCompleteness::Complete {
                        word_min: 0,
                        word_max: 0,
                        initialized_ticks: 0,
                    },
                    tick_spacing: 10,
                    ticks: BTreeMap::new(),
                },
                PoolProtocol::AerodromeCL => ProtocolPoolState::AerodromeCL {
                    sqrt_price_x96: U256::from(1_u128 << 96),
                    tick: 0,
                    liquidity: 1_000_000,
                    tick_completeness: crate::pool_state::TickMapCompleteness::Complete {
                        word_min: 0,
                        word_max: 0,
                        initialized_ticks: 0,
                    },
                    tick_spacing: 100,
                    ticks: BTreeMap::new(),
                },
                _ => unreachable!(),
            };
            store.initialize_pool(id, st, 200, hash(200)).unwrap();
        }

        let mk_q = |pool: Address,
                    proto: PoolProtocol,
                    amount_out: u128,
                    src: QuoteProvenanceSource| RecordedPairQuote {
            chain_id: 8453,
            block_number: 200,
            block_hash: hash(200),
            pool,
            protocol: proto,
            token_in: weth,
            token_out: usdc,
            amount_in_wei: 10_000_000_000_000_000, // 0.01 WETH
            amount_out_wei: amount_out,
            source: src,
        };

        let q_a = mk_q(
            p_a,
            PoolProtocol::UniswapV3,
            30_000_000,
            QuoteProvenanceSource::ExactBlockRpcQuoter,
        );
        let q_b = mk_q(
            p_b,
            PoolProtocol::AerodromeCL,
            30_100_000,
            QuoteProvenanceSource::ExactBlockRpcQuoter,
        );
        let q_c = mk_q(
            p_c,
            PoolProtocol::UniswapV2,
            30_200_000,
            QuoteProvenanceSource::ExactBlockRpcQuoter,
        );

        // 1. One-pool evidence MUST be rejected (minimum 2 independent pools required)
        let mut blk = RecordedBlockData {
            block_number: 200,
            block_hash: hash(200),
            parent_hash: hash(199),
            base_fee_per_gas_wei: Some(5_000_000),
            estimated_l1_fee_wei: Some(1_000_000_000),
            estimated_l1_fee_source: Some(CostSource::EstimatedGasPriceOracleCalldataOnly),
            financing: mk_fin(200, 0),
            events: vec![],
            recorded_quotes: vec![q_a.clone()],
        };
        assert!(
            select_execution_block_usdc_eth_reference_price(&store, &blk)
                .unwrap_err()
                .contains("USDC_ETH_REFERENCE_PRICE_INSUFFICIENT_POOLS")
        );

        // 2. Two-pool evidence succeeds with independent_pool_count == 2
        blk.recorded_quotes = vec![q_a.clone(), q_b.clone()];
        let ev_two = select_execution_block_usdc_eth_reference_price(&store, &blk).unwrap();
        assert_eq!(ev_two.independent_pool_count, 2);
        assert_eq!(ev_two.min_pool_rate_raw, 3_000_000_000);
        assert_eq!(ev_two.max_pool_rate_raw, 3_010_000_000);
        assert_eq!(ev_two.dispersion_bps, 33);

        // 3. Three-pool median selection & 4. Quote-order invariance
        blk.recorded_quotes = vec![q_c.clone(), q_a.clone(), q_b.clone()];
        let ev_three_1 = select_execution_block_usdc_eth_reference_price(&store, &blk).unwrap();
        blk.recorded_quotes = vec![q_b.clone(), q_c.clone(), q_a.clone()];
        let ev_three_2 = select_execution_block_usdc_eth_reference_price(&store, &blk).unwrap();
        assert_eq!(ev_three_1, ev_three_2);
        assert_eq!(ev_three_1.independent_pool_count, 3);
        assert_eq!(ev_three_1.derived_usdc_per_eth_raw, 3_010_000_000);
        assert_eq!(ev_three_1.source_pool, p_b);

        // 5. Divergence just below 5% (499 bps -> accepted) and just above 5% (501 bps -> rejected)
        let q_below_5pct = mk_q(
            p_b,
            PoolProtocol::AerodromeCL,
            31_497_000,
            QuoteProvenanceSource::ExactBlockRpcQuoter,
        );
        blk.recorded_quotes = vec![q_a.clone(), q_below_5pct];
        let ev_below = select_execution_block_usdc_eth_reference_price(&store, &blk).unwrap();
        assert_eq!(ev_below.dispersion_bps, 499);

        let q_above_5pct = mk_q(
            p_b,
            PoolProtocol::AerodromeCL,
            31_503_000,
            QuoteProvenanceSource::ExactBlockRpcQuoter,
        );
        blk.recorded_quotes = vec![q_a.clone(), q_above_5pct];
        assert!(
            select_execution_block_usdc_eth_reference_price(&store, &blk)
                .unwrap_err()
                .contains("USDC_ETH_REFERENCE_PRICE_INCONSISTENT")
        );

        // 6. Invalid pool identity & invalid quote provenance rejected
        let q_wrong_proto = mk_q(
            p_b,
            PoolProtocol::UniswapV3,
            30_100_000,
            QuoteProvenanceSource::ExactBlockRpcQuoter,
        );
        let q_uninit_pool = mk_q(
            p_uninit,
            PoolProtocol::UniswapV3,
            30_100_000,
            QuoteProvenanceSource::ExactBlockRpcQuoter,
        );
        let q_synthetic = mk_q(
            p_c,
            PoolProtocol::UniswapV2,
            30_100_000,
            QuoteProvenanceSource::SyntheticOrUnverified,
        );
        blk.recorded_quotes = vec![q_a.clone(), q_wrong_proto, q_uninit_pool, q_synthetic];
        assert!(
            select_execution_block_usdc_eth_reference_price(&store, &blk)
                .unwrap_err()
                .contains("USDC_ETH_REFERENCE_PRICE_INSUFFICIENT_POOLS(found=1,required=2)")
        );

        // 7. Integer rounding & conversion overflow
        assert_eq!(scale_eth_wei_to_usdc_raw_ceil(1, 3_000_000_000), Some(1));
        assert_eq!(scale_eth_wei_to_usdc_raw_ceil(0, 3_000_000_000), Some(0));
        assert_eq!(scale_eth_wei_to_usdc_raw_ceil(u128::MAX, u128::MAX), None);
    }

    #[test]
    fn test_usdc_reference_price_intra_pool_impact_bounds() {
        use std::str::FromStr;
        let weth = Address::from_str("0x4200000000000000000000000000000000000006").unwrap();
        let usdc = Address::from_str("0x833589fcd6edb6e08f4c7c32d4f71b54bda02913").unwrap();
        let p_a = addr(0x51);
        let p_b = addr(0x52);

        let mut store = PoolStateStore::new(8453);
        let id_a = PoolId::new(
            8453,
            p_a,
            PoolProtocol::UniswapV3,
            weth,
            usdc,
            None,
            Some(500),
            None,
            Some(10),
        )
        .unwrap();
        let id_b = PoolId::new(
            8453,
            p_b,
            PoolProtocol::AerodromeCL,
            weth,
            usdc,
            None,
            None,
            None,
            Some(100),
        )
        .unwrap();
        let st_v3 = ProtocolPoolState::UniswapV3 {
            sqrt_price_x96: U256::from(1_u128 << 96),
            tick: 0,
            liquidity: 1_000_000,
            tick_completeness: crate::pool_state::TickMapCompleteness::Complete {
                word_min: 0,
                word_max: 0,
                initialized_ticks: 0,
            },
            tick_spacing: 10,
            ticks: BTreeMap::new(),
        };
        let st_aero = ProtocolPoolState::AerodromeCL {
            sqrt_price_x96: U256::from(1_u128 << 96),
            tick: 0,
            liquidity: 1_000_000,
            tick_completeness: crate::pool_state::TickMapCompleteness::Complete {
                word_min: 0,
                word_max: 0,
                initialized_ticks: 0,
            },
            tick_spacing: 100,
            ticks: BTreeMap::new(),
        };
        store.initialize_pool(id_a, st_v3, 200, hash(200)).unwrap();
        store
            .initialize_pool(id_b, st_aero, 200, hash(200))
            .unwrap();

        let mk =
            |pool: Address, proto: PoolProtocol, amt_in: u128, amt_out: u128| RecordedPairQuote {
                chain_id: 8453,
                block_number: 200,
                block_hash: hash(200),
                pool,
                protocol: proto,
                token_in: weth,
                token_out: usdc,
                amount_in_wei: amt_in,
                amount_out_wei: amt_out,
                source: QuoteProvenanceSource::ExactBlockRpcQuoter,
            };

        // p_a has 0.01 WETH -> 30.00 USDC (3000/ETH) and 0.05 WETH -> 147.075 USDC (2941.5/ETH)
        // max_rate * 10000 = 3_000_000_000 * 10000 = 3.0e13
        // min_rate * 10200 = 2_941_500_000 * 10200 = 3.00033e13 -> 199 bps (within 200 bps!)
        let q_a_small = mk(
            p_a,
            PoolProtocol::UniswapV3,
            10_000_000_000_000_000,
            30_000_000,
        );
        let q_a_within = mk(
            p_a,
            PoolProtocol::UniswapV3,
            50_000_000_000_000_000,
            147_075_000,
        );
        let q_b_small = mk(
            p_b,
            PoolProtocol::AerodromeCL,
            10_000_000_000_000_000,
            30_000_000,
        );

        let mut blk = RecordedBlockData {
            block_number: 200,
            block_hash: hash(200),
            parent_hash: hash(199),
            base_fee_per_gas_wei: Some(5_000_000),
            estimated_l1_fee_wei: Some(1_000_000_000),
            estimated_l1_fee_source: Some(CostSource::EstimatedGasPriceOracleCalldataOnly),
            financing: mk_fin(200, 0),
            events: vec![],
            recorded_quotes: vec![q_a_small.clone(), q_a_within, q_b_small.clone()],
        };
        let ev_ok = select_execution_block_usdc_eth_reference_price(&store, &blk).unwrap();
        assert_eq!(ev_ok.independent_pool_count, 2);
        assert!(ev_ok.method.contains("MedianFeeInclusiveExecutableQuotes"));

        // Now p_a has 0.05 WETH -> 147.00 USDC (2940/ETH): 3000/2940 = 204 bps > 200 bps -> p_a excluded!
        // Leaving only p_b (1 pool) -> fails with INSUFFICIENT_POOLS(found=1,required=2).
        let q_a_exceed = mk(
            p_a,
            PoolProtocol::UniswapV3,
            50_000_000_000_000_000,
            147_000_000,
        );
        blk.recorded_quotes = vec![q_a_small, q_a_exceed, q_b_small];
        assert!(
            select_execution_block_usdc_eth_reference_price(&store, &blk)
                .unwrap_err()
                .contains("USDC_ETH_REFERENCE_PRICE_INSUFFICIENT_POOLS(found=1,required=2)")
        );
    }
}
