use alloy::primitives::{Address, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::sol;
use anyhow::{Context, Result};
use shared::completeness::{
    BlockCoverageMetrics, ChainCompletenessReport, CheckpointPersistenceWorker,
    DataCompletenessStore, DataFailureKind, DataProvenance, FailureBreakdown, RangeSource,
};
use shared::config::{redact_url_credentials, SystemConfig};
use shared::ledger::{
    canonical_event_key, DurableRecoveryLedger, DurableRecoverySummary, VirtualLedger,
};
use shared::types::{
    ArbitrageSignal, FilteredCandidateRecord, PipelineTelemetryEvent, ScanMode, SimulatedTrade,
    TelemetryCounters,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::str::FromStr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::{error, info, warn};

const BASE_MAINNET_CHAIN_ID: u64 = 8453;
const BALANCER_PCT_PER_BPS: u128 = 100_000_000_000_000; // 1e14 in 1e18 fixed-point = 1 bps

sol! {
    #[sol(rpc)]
    interface IBalancerVaultFee {
        function getProtocolFeesCollector() external view returns (address);
    }

    #[sol(rpc)]
    interface IProtocolFeesCollector {
        function getFlashLoanFeePercentage() external view returns (uint256);
    }
}

fn validate_balancer_fee_state(
    chain_id: u64,
    fee_pct_1e18: U256,
    configured_flash_fee_bps: u128,
    dry_run: bool,
) -> Result<()> {
    if chain_id != BASE_MAINNET_CHAIN_ID {
        let msg = format!(
            "RPC chain ID mismatch during Balancer fee check: expected Base Mainnet ({BASE_MAINNET_CHAIN_ID}), got {chain_id}"
        );
        if dry_run {
            warn!("{msg} (continuing because DRY_RUN=true)");
            return Ok(());
        } else {
            anyhow::bail!(msg);
        }
    }

    // Compare full U256 precision (no truncation of fractional bps < 1 bps)
    let expected_pct_1e18 = U256::from(configured_flash_fee_bps) * U256::from(BALANCER_PCT_PER_BPS);
    if fee_pct_1e18 != expected_pct_1e18 {
        let msg = format!(
            "On-chain Balancer flash loan fee ({fee_pct_1e18} in 1e18 fixed-point) mismatches configured FLASH_LOAN_FEE_BPS={configured_flash_fee_bps} (expected {expected_pct_1e18})"
        );
        if dry_run {
            warn!("{msg} (continuing because DRY_RUN=true)");
            return Ok(());
        } else {
            anyhow::bail!(msg);
        }
    }

    Ok(())
}

async fn verify_balancer_flash_loan_fee(cfg: &SystemConfig) -> Result<()> {
    let url = match cfg
        .rpc_url
        .parse()
        .context("Invalid RPC_URL during Balancer fee check")
    {
        Ok(u) => u,
        Err(e) => {
            if cfg.dry_run {
                warn!("{e:#}");
                return Ok(());
            }
            return Err(e);
        }
    };
    let vault_addr = match Address::from_str(&cfg.balancer_vault) {
        Ok(a) => a,
        Err(e) => {
            if cfg.dry_run {
                warn!("Invalid BALANCER_VAULT during fee check: {e:#}");
                return Ok(());
            }
            return Err(e.into());
        }
    };
    let provider = ProviderBuilder::new().on_http(url);
    let chain_id = match provider.get_chain_id().await {
        Ok(id) => id,
        Err(e) => {
            if cfg.dry_run {
                warn!("Failed to read eth_chainId during Balancer fee check: {e:#}");
                return Ok(());
            }
            return Err(e.into());
        }
    };
    if chain_id != BASE_MAINNET_CHAIN_ID {
        return validate_balancer_fee_state(
            chain_id,
            U256::ZERO,
            cfg.flash_loan_fee_bps,
            cfg.dry_run,
        );
    }

    let vault = IBalancerVaultFee::new(vault_addr, &provider);
    let collector = match vault.getProtocolFeesCollector().call().await {
        Ok(col_ret) => col_ret._0,
        Err(e) => {
            if cfg.dry_run {
                warn!("Failed to read Balancer getProtocolFeesCollector: {e:#}");
                return Ok(());
            }
            return Err(e.into());
        }
    };
    let pfc = IProtocolFeesCollector::new(collector, &provider);
    let fee_pct_1e18 = match pfc.getFlashLoanFeePercentage().call().await {
        Ok(fee_ret) => fee_ret._0,
        Err(e) => {
            if cfg.dry_run {
                warn!("Failed to read Balancer getFlashLoanFeePercentage: {e:#}");
                return Ok(());
            }
            return Err(e.into());
        }
    };

    info!(
        chain_id,
        balancer_vault = %vault_addr,
        fee_collector = %collector,
        fee_pct_1e18 = %fee_pct_1e18,
        expected_fee_pct_1e18 = %(U256::from(cfg.flash_loan_fee_bps) * U256::from(BALANCER_PCT_PER_BPS)),
        configured_flash_fee_bps = cfg.flash_loan_fee_bps,
        "Verified on-chain Balancer Vault flash loan fee"
    );
    validate_balancer_fee_state(chain_id, fee_pct_1e18, cfg.flash_loan_fee_bps, cfg.dry_run)
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq)]
struct CandidateReplayResult {
    block_number: u64,
    symbol: String,
    direction_label: String,
    gross_inr: f64,
    l2_gas_inr: Option<f64>,
    l1_fee_inr: Option<f64>,
    flash_fee_inr: f64,
    tax_inr: f64,
    net_inr: Option<f64>,
    meets_target: Option<bool>,
    missing_data: bool,
}

#[cfg(test)]
fn replay_candidate_through_cost_model(
    rec: &FilteredCandidateRecord,
    l2_gas_wei: Option<u128>,
    l1_fee_wei: Option<u128>,
    flash_loan_fee_bps: u128,
    eth_inr_rate: f64,
    min_net_profit_inr: f64,
) -> CandidateReplayResult {
    let gross_inr = (rec.gross_wei as f64 / 1e18_f64) * eth_inr_rate;
    let flash_wei = (rec.loan_wei * flash_loan_fee_bps) / 10_000;
    let flash_fee_inr = (flash_wei as f64 / 1e18_f64) * eth_inr_rate;
    match (l2_gas_wei, l1_fee_wei) {
        (Some(l2), Some(l1)) => {
            let total_gas = l2.saturating_add(l1);
            let eval = shared::tax::evaluate_inr_profitability(
                rec.loan_wei,
                rec.expected_final_wei,
                flash_loan_fee_bps,
                true,
                0,
                total_gas,
                eth_inr_rate,
                min_net_profit_inr,
            );
            CandidateReplayResult {
                block_number: rec.block_number,
                symbol: rec.symbol.clone(),
                direction_label: rec.direction_label.clone(),
                gross_inr: eval.gross_gain_inr,
                l2_gas_inr: Some((l2 as f64 / 1e18_f64) * eth_inr_rate),
                l1_fee_inr: Some((l1 as f64 / 1e18_f64) * eth_inr_rate),
                flash_fee_inr: eval.flash_loan_fee_inr,
                tax_inr: eval.tax_liability_inr,
                net_inr: Some(eval.true_net_profit_inr),
                meets_target: Some(eval.meets_target),
                missing_data: false,
            }
        }
        (l2_opt, l1_opt) => CandidateReplayResult {
            block_number: rec.block_number,
            symbol: rec.symbol.clone(),
            direction_label: rec.direction_label.clone(),
            gross_inr,
            l2_gas_inr: l2_opt.map(|v| (v as f64 / 1e18_f64) * eth_inr_rate),
            l1_fee_inr: l1_opt.map(|v| (v as f64 / 1e18_f64) * eth_inr_rate),
            flash_fee_inr,
            tax_inr: 0.0,
            net_inr: None,
            meets_target: None,
            missing_data: true,
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PercentileStats {
    n: usize,
    p50: u64,
    p90: u64,
    p95: u64,
    p99: u64,
    max: u64,
}

#[derive(Default)]
struct LatencyTelemetryAggregator {
    retain_cap_override: Option<usize>,
    blocks_scanned_realtime: u64,
    blocks_scanned_recovery: u64,
    exact_block_scans_ok: u64,
    latest_state_scans_ok: u64,
    unique_exact_blocks_ok: BTreeSet<u64>,
    unique_exact_blocks_ok_total: u64,
    block_scan_failures: u64,
    coalesced_headers: u64,
    ws_rx_to_consume_us: Vec<u64>,
    consume_to_scan_start_us: Vec<u64>,
    rpc_quote_us: Vec<u64>,
    rate_limit_sleep_us: Vec<u64>,
    semaphore_wait_us: Vec<u64>,
    realtime_semaphore_wait_us: Vec<u64>,
    recovery_semaphore_wait_us: Vec<u64>,
    leg1_batch_wall_us: Vec<u64>,
    leg2_batch_wall_us: Vec<u64>,
    total_scan_wall_us: Vec<u64>,
    rpc_request_start_interval_us: Vec<u64>,
    rpc_request_count: u64,
    rt_rpc_requests: u64,
    rec_rpc_requests: u64,
    route_compute_us: Vec<u64>,
    prefilter_us: Vec<u64>,
    signal_queue_wait_us: Vec<u64>,
    sim_us: Vec<u64>,
    total_header_to_sim_us: Vec<u64>,
    leg1_calls_total: u64,
    leg1_calls_ok: u64,
    leg2_calls_raw: u64,
    leg2_calls_total: u64,
    leg2_calls_ok: u64,
    usable_routes: u64,
    raw_candidates: u64,
    prefiltered_candidates: u64,
    filtered_out: u64,
    filter_reasons: BTreeMap<&'static str, u64>,
    filter_by_symbol: BTreeMap<String, u64>,
    filter_max_gross_wei: u128,
    filter_floor_ratio_bps: Vec<u64>,
    filtered_samples: VecDeque<FilteredCandidateRecord>,
    stale_signals: u64,
    simulated_total: u64,
    simulated_approved: u64,
    sim_failures: u64,
    sim_failure_reasons: BTreeMap<&'static str, u64>,
    block_gaps: u64,
    duplicate_headers: u64,
    out_of_order_headers: u64,
    overflow_dropped_headers: u64,
    overflow_dropped_blocks: BTreeSet<u64>,
    recovery_enqueued_blocks: BTreeSet<u64>,
    recovery_queue_dropped_blocks: BTreeSet<u64>,
    recovery_queued: usize,
    recovery_in_flight: usize,
    recovery_backlog_total: usize,
    recovery_attempted_blocks: BTreeSet<u64>,
    recovery_succeeded_blocks: BTreeSet<u64>,
    recovery_failed_blocks: BTreeSet<u64>,
    permanently_unrecovered_blocks: BTreeSet<u64>,
    lifetime_recovery_enqueued: u64,
    lifetime_recovery_queue_dropped: u64,
    lifetime_recovery_completed: u64,
    lifetime_recovery_failed: u64,
    unique_recovery_enqueued_total: u64,
    unique_recovery_completed_total: u64,
    unique_recovery_failed_total: u64,
    recovery_retry_failures: u64,
    blocks_with_retry_attempt_failures: BTreeSet<(u64, u64)>,
    rpc_errors: u64,
    rpc_429_errors: u64,
    rpc_retries: u64,
    signal_send_wait_us: Vec<u64>,
    signal_send_failures: u64,
    signal_backpressure_events: u64,
    max_signal_queue_depth: usize,
    revalidated_signals: u64,
    revalidation_rejected: u64,
    revalidation_reject_reasons: BTreeMap<&'static str, u64>,
    reval_us: Vec<u64>,
    // Authoritative session-lifetime, chain-scoped unique-block sets (independent of bounded
    // diagnostic retention sets; process-local and cleared when the session ends).
    session_exact_scanned: BTreeSet<(u64, u64)>,
    session_enqueued: BTreeSet<(u64, u64)>,
    session_recovered: BTreeSet<(u64, u64)>,
    session_failed: BTreeSet<(u64, u64)>,
    // Explicit scheduled range and Phase 0.7.0 completeness state
    scheduled_from_block: Option<u64>,
    scheduled_to_block: Option<u64>,
    session_delayed_blocks: BTreeSet<u64>,
    session_unrecovered_blocks: BTreeSet<u64>,
    session_failures: FailureBreakdown,
}

impl LatencyTelemetryAggregator {
    fn note_scheduled_block(&mut self, blk: u64) {
        if blk == 0 {
            return;
        }
        self.scheduled_from_block = Some(match self.scheduled_from_block {
            Some(cur) => cur.min(blk),
            None => blk,
        });
        self.scheduled_to_block = Some(match self.scheduled_to_block {
            Some(cur) => cur.max(blk),
            None => blk,
        });
    }

    fn record(&mut self, ev: PipelineTelemetryEvent) -> bool {
        self.record_for_chain(BASE_MAINNET_CHAIN_ID, ev)
    }

    fn session_unique_counts(&self, chain_id: u64) -> (u64, u64, u64, u64) {
        let count_chain = |set: &BTreeSet<(u64, u64)>| -> u64 {
            set.range((chain_id, 0)..=(chain_id, u64::MAX)).count() as u64
        };
        (
            count_chain(&self.session_exact_scanned),
            count_chain(&self.session_enqueued),
            count_chain(&self.session_recovered),
            count_chain(&self.session_failed),
        )
    }

    fn record_for_chain(&mut self, chain_id: u64, ev: PipelineTelemetryEvent) -> bool {
        let cap = self.retain_cap();
        match ev {
            PipelineTelemetryEvent::BlockScanned {
                block_number,
                is_recovery,
                scan_mode,
                ws_rx_to_consume_us,
                consume_to_scan_start_us,
                rpc_quote_us,
                rate_limit_sleep_us,
                semaphore_wait_us,
                leg1_batch_wall_us,
                leg2_batch_wall_us,
                total_scan_wall_us,
                rpc_request_count,
                rpc_request_start_interval_us,
                route_compute_us,
                prefilter_us,
                leg1_calls_total,
                leg1_calls_ok,
                leg2_calls_raw,
                leg2_calls_total,
                leg2_calls_ok,
                usable_routes,
                raw_candidates,
                prefiltered_candidates,
                ..
            } => {
                self.note_scheduled_block(block_number);
                if is_recovery {
                    self.blocks_scanned_recovery += 1;
                    self.rec_rpc_requests += rpc_request_count;
                } else {
                    self.blocks_scanned_realtime += 1;
                    self.rt_rpc_requests += rpc_request_count;
                }
                match scan_mode {
                    ScanMode::ExactBlock => {
                        self.exact_block_scans_ok += 1;
                        Self::insert_bounded_cap(
                            &mut self.unique_exact_blocks_ok,
                            block_number,
                            cap,
                        );
                        if self.session_exact_scanned.insert((chain_id, block_number)) {
                            self.unique_exact_blocks_ok_total += 1;
                        }
                        if is_recovery {
                            self.session_delayed_blocks.insert(block_number);
                        }
                        self.session_unrecovered_blocks.remove(&block_number);
                        self.recovery_queue_dropped_blocks.remove(&block_number);
                        self.permanently_unrecovered_blocks.remove(&block_number);
                    }
                    ScanMode::LatestState => {
                        self.latest_state_scans_ok += 1;
                    }
                }
                self.rpc_request_count += rpc_request_count;
                self.leg1_calls_total += leg1_calls_total as u64;
                self.leg1_calls_ok += leg1_calls_ok as u64;
                self.leg2_calls_raw += leg2_calls_raw as u64;
                self.leg2_calls_total += leg2_calls_total as u64;
                self.leg2_calls_ok += leg2_calls_ok as u64;
                self.usable_routes += usable_routes as u64;
                self.raw_candidates += raw_candidates as u64;
                self.prefiltered_candidates += prefiltered_candidates as u64;
                if let Some(ws_us) = ws_rx_to_consume_us {
                    Self::push_capped(&mut self.ws_rx_to_consume_us, ws_us);
                }
                Self::push_capped(&mut self.consume_to_scan_start_us, consume_to_scan_start_us);
                Self::push_capped(&mut self.rpc_quote_us, rpc_quote_us);
                Self::push_capped(&mut self.rate_limit_sleep_us, rate_limit_sleep_us);
                Self::push_capped(&mut self.semaphore_wait_us, semaphore_wait_us);
                if is_recovery {
                    Self::push_capped(&mut self.recovery_semaphore_wait_us, semaphore_wait_us);
                } else {
                    Self::push_capped(&mut self.realtime_semaphore_wait_us, semaphore_wait_us);
                }
                Self::push_capped(&mut self.leg1_batch_wall_us, leg1_batch_wall_us);
                Self::push_capped(&mut self.leg2_batch_wall_us, leg2_batch_wall_us);
                Self::push_capped(&mut self.total_scan_wall_us, total_scan_wall_us);
                for iv in rpc_request_start_interval_us {
                    Self::push_capped(&mut self.rpc_request_start_interval_us, iv);
                }
                Self::push_capped(&mut self.route_compute_us, route_compute_us);
                Self::push_capped(&mut self.prefilter_us, prefilter_us);
                if is_recovery {
                    // Wait for the immediately following RecoveryOutcome event before logging snapshot
                    false
                } else {
                    let total = self.blocks_scanned_realtime + self.blocks_scanned_recovery;
                    total == 1 || total % 20 == 0
                }
            }
            PipelineTelemetryEvent::HeadersCoalesced { skipped_count, .. } => {
                self.coalesced_headers += skipped_count;
                false
            }
            PipelineTelemetryEvent::BlockDeliveryIssue {
                kind,
                block_number,
                expected_block,
                first_missing_block,
                unrecovered_count,
                missing_count,
                ..
            } => {
                self.note_scheduled_block(block_number);
                self.note_scheduled_block(expected_block);
                self.note_scheduled_block(first_missing_block);
                match kind {
                    "BLOCK_GAP" => {
                        self.block_gaps += 1;
                        for blk in first_missing_block
                            ..first_missing_block.saturating_add(unrecovered_count)
                        {
                            if !self.session_exact_scanned.contains(&(chain_id, blk))
                                && !self.session_recovered.contains(&(chain_id, blk))
                            {
                                self.session_unrecovered_blocks.insert(blk);
                            }
                            if !self.unique_exact_blocks_ok.contains(&blk)
                                && !self.recovery_succeeded_blocks.contains(&blk)
                            {
                                Self::insert_bounded_cap(
                                    &mut self.permanently_unrecovered_blocks,
                                    blk,
                                    cap,
                                );
                            }
                        }
                    }
                    "DUPLICATE_HEADER" => self.duplicate_headers += 1,
                    "OUT_OF_ORDER_HEADER" => self.out_of_order_headers += 1,
                    "QUEUE_OVERFLOW_DROPPED" => {
                        self.overflow_dropped_headers += missing_count;
                        Self::insert_bounded_cap(
                            &mut self.overflow_dropped_blocks,
                            block_number,
                            cap,
                        );
                    }
                    "RECOVERY_FAILED" => {
                        Self::insert_bounded_cap(
                            &mut self.recovery_attempted_blocks,
                            block_number,
                            cap,
                        );
                        if self.session_failed.insert((chain_id, block_number)) {
                            self.unique_recovery_failed_total += 1;
                        }
                        if !self.recovery_succeeded_blocks.contains(&block_number)
                            && !self.unique_exact_blocks_ok.contains(&block_number)
                        {
                            Self::insert_bounded_cap(
                                &mut self.recovery_failed_blocks,
                                block_number,
                                cap,
                            );
                            Self::insert_bounded_cap(
                                &mut self.permanently_unrecovered_blocks,
                                block_number,
                                cap,
                            );
                        }
                    }
                    _ => {}
                }
                false
            }
            PipelineTelemetryEvent::RecoveryRetryAttemptFailed {
                block_number,
                attempt: _,
                failure_kind,
                ..
            } => {
                self.note_scheduled_block(block_number);
                self.recovery_retry_failures += 1;
                self.blocks_with_retry_attempt_failures
                    .insert((chain_id, block_number));
                self.session_failures.record(failure_kind);
                false
            }
            PipelineTelemetryEvent::RecoveryOutcome {
                block_number,
                succeeded,
                failure_kind,
                ..
            } => {
                self.note_scheduled_block(block_number);
                Self::insert_bounded_cap(&mut self.recovery_attempted_blocks, block_number, cap);
                if succeeded {
                    self.lifetime_recovery_completed += 1;
                    Self::insert_bounded_cap(
                        &mut self.recovery_succeeded_blocks,
                        block_number,
                        cap,
                    );
                    if self.session_recovered.insert((chain_id, block_number)) {
                        self.unique_recovery_completed_total += 1;
                    }
                    self.session_unrecovered_blocks.remove(&block_number);
                    self.recovery_failed_blocks.remove(&block_number);
                    self.recovery_queue_dropped_blocks.remove(&block_number);
                    self.permanently_unrecovered_blocks.remove(&block_number);
                } else {
                    self.lifetime_recovery_failed += 1;
                    if self.session_failed.insert((chain_id, block_number)) {
                        self.unique_recovery_failed_total += 1;
                    }
                    if !self
                        .blocks_with_retry_attempt_failures
                        .contains(&(chain_id, block_number))
                    {
                        self.session_failures
                            .record(failure_kind.unwrap_or(DataFailureKind::UnknownRpcError));
                    }
                    if !self.session_recovered.contains(&(chain_id, block_number))
                        && !self
                            .session_exact_scanned
                            .contains(&(chain_id, block_number))
                    {
                        self.session_unrecovered_blocks.insert(block_number);
                    }
                    if !self.recovery_succeeded_blocks.contains(&block_number)
                        && !self.unique_exact_blocks_ok.contains(&block_number)
                    {
                        Self::insert_bounded_cap(
                            &mut self.recovery_failed_blocks,
                            block_number,
                            cap,
                        );
                        Self::insert_bounded_cap(
                            &mut self.permanently_unrecovered_blocks,
                            block_number,
                            cap,
                        );
                    }
                }
                let total = self.blocks_scanned_realtime + self.blocks_scanned_recovery;
                total > 0 && total % 20 == 0
            }
            PipelineTelemetryEvent::RecoveryBacklogUpdated {
                enqueued_block,
                dropped_block,
                queued,
                in_flight,
                backlog_total,
            } => {
                if let Some(blk) = enqueued_block {
                    self.note_scheduled_block(blk);
                    self.session_delayed_blocks.insert(blk);
                    self.lifetime_recovery_enqueued += 1;
                    Self::insert_bounded_cap(&mut self.recovery_enqueued_blocks, blk, cap);
                    if self.session_enqueued.insert((chain_id, blk)) {
                        self.unique_recovery_enqueued_total += 1;
                    }
                }
                if let Some(blk) = dropped_block {
                    self.note_scheduled_block(blk);
                    self.lifetime_recovery_queue_dropped += 1;
                    if !self.session_exact_scanned.contains(&(chain_id, blk))
                        && !self.session_recovered.contains(&(chain_id, blk))
                    {
                        self.session_unrecovered_blocks.insert(blk);
                    }
                    Self::insert_bounded_cap(&mut self.recovery_queue_dropped_blocks, blk, cap);
                    if !self.unique_exact_blocks_ok.contains(&blk)
                        && !self.recovery_succeeded_blocks.contains(&blk)
                    {
                        Self::insert_bounded_cap(
                            &mut self.permanently_unrecovered_blocks,
                            blk,
                            cap,
                        );
                    }
                }
                self.recovery_queued = queued;
                self.recovery_in_flight = in_flight;
                self.recovery_backlog_total = backlog_total;
                false
            }
            PipelineTelemetryEvent::RpcBatchResult {
                rpc_errors,
                rate_limit_429s,
                retries,
                failure_kinds,
                ..
            } => {
                self.rpc_errors += rpc_errors;
                self.rpc_429_errors += rate_limit_429s;
                self.rpc_retries += retries;
                if !failure_kinds.is_empty() {
                    for kind in failure_kinds {
                        self.session_failures.record(kind);
                    }
                } else if rpc_errors > 0 {
                    for _ in 0..rate_limit_429s {
                        self.session_failures.record(DataFailureKind::RateLimited);
                    }
                    for _ in 0..rpc_errors.saturating_sub(rate_limit_429s) {
                        self.session_failures
                            .record(DataFailureKind::UnknownRpcError);
                    }
                }
                false
            }
            PipelineTelemetryEvent::SignalFilteredOut {
                block_number,
                symbol,
                direction_label,
                base_token,
                quote_token,
                leg1,
                leg2,
                loan_wei,
                expected_final_wei,
                reason,
                gross_wei,
                min_cost_floor_wei,
                prefilter_us,
            } => {
                self.filtered_out += 1;
                *self.filter_reasons.entry(reason).or_insert(0) += 1;
                *self.filter_by_symbol.entry(symbol.clone()).or_insert(0) += 1;
                if gross_wei > self.filter_max_gross_wei {
                    self.filter_max_gross_wei = gross_wei;
                }
                let ratio_bps = if min_cost_floor_wei > 0 {
                    let r = (gross_wei.saturating_mul(10_000) / min_cost_floor_wei)
                        .min(u64::MAX as u128) as u64;
                    Self::push_capped(&mut self.filter_floor_ratio_bps, r);
                    r
                } else {
                    0
                };
                if self.filtered_samples.len() >= 50 {
                    self.filtered_samples.pop_front();
                }
                let rec = FilteredCandidateRecord {
                    block_number,
                    symbol,
                    direction_label: direction_label.to_string(),
                    base_token,
                    quote_token,
                    leg1,
                    leg2,
                    loan_wei,
                    expected_final_wei,
                    reason: reason.to_string(),
                    gross_wei,
                    min_cost_floor_wei,
                    ratio_bps,
                    prefilter_us,
                };
                if let Ok(json_line) = serde_json::to_string(&rec) {
                    info!("FILTERED_CANDIDATE_JSON={json_line}");
                }
                self.filtered_samples.push_back(rec);
                Self::push_capped(&mut self.prefilter_us, prefilter_us);
                false
            }
            PipelineTelemetryEvent::SignalQueued {
                queue_depth,
                backpressure,
                send_wait_us,
                send_failed,
                ..
            } => {
                if queue_depth > self.max_signal_queue_depth {
                    self.max_signal_queue_depth = queue_depth;
                }
                if backpressure {
                    self.signal_backpressure_events += 1;
                }
                Self::push_capped(&mut self.signal_send_wait_us, send_wait_us);
                if send_failed {
                    self.signal_send_failures += 1;
                }
                false
            }
            PipelineTelemetryEvent::SignalStale { .. } => {
                self.stale_signals += 1;
                false
            }
            PipelineTelemetryEvent::SignalRevalidated { reval_us, .. } => {
                self.revalidated_signals += 1;
                Self::push_capped(&mut self.reval_us, reval_us);
                false
            }
            PipelineTelemetryEvent::SignalRevalidationRejected {
                reason, reval_us, ..
            } => {
                self.revalidation_rejected += 1;
                *self.revalidation_reject_reasons.entry(reason).or_insert(0) += 1;
                Self::push_capped(&mut self.reval_us, reval_us);
                false
            }
            PipelineTelemetryEvent::SignalSimFailed { reason, .. } => {
                self.sim_failures += 1;
                *self.sim_failure_reasons.entry(reason).or_insert(0) += 1;
                false
            }
            PipelineTelemetryEvent::BlockScanFailed {
                block_number,
                is_recovery,
                failure_kind,
                ..
            } => {
                self.note_scheduled_block(block_number);
                if is_recovery {
                    self.session_delayed_blocks.insert(block_number);
                }
                if !self
                    .session_exact_scanned
                    .contains(&(chain_id, block_number))
                    && !self.session_recovered.contains(&(chain_id, block_number))
                {
                    self.session_unrecovered_blocks.insert(block_number);
                }
                self.session_failures.record(failure_kind);
                self.session_failed.insert((chain_id, block_number));
                self.block_scan_failures += 1;
                false
            }
            PipelineTelemetryEvent::SignalSimulated {
                approved,
                signal_queue_wait_us,
                sim_us,
                total_header_to_sim_us,
                ..
            } => {
                self.simulated_total += 1;
                if approved {
                    self.simulated_approved += 1;
                }
                Self::push_capped(&mut self.signal_queue_wait_us, signal_queue_wait_us);
                Self::push_capped(&mut self.sim_us, sim_us);
                if let Some(tot) = total_header_to_sim_us {
                    Self::push_capped(&mut self.total_header_to_sim_us, tot);
                }
                false
            }
        }
    }

    fn retain_cap(&self) -> usize {
        self.retain_cap_override.unwrap_or(20_000)
    }

    fn insert_bounded_cap(set: &mut BTreeSet<u64>, blk: u64, max_retain: usize) -> bool {
        let inserted = set.insert(blk);
        while set.len() > max_retain {
            if let Some(&oldest) = set.iter().next() {
                set.remove(&oldest);
            } else {
                break;
            }
        }
        inserted
    }

    fn push_capped(buf: &mut Vec<u64>, val: u64) {
        if buf.len() >= 500 {
            buf.remove(0);
        }
        buf.push(val);
    }

    /// Nearest-rank percentile calculation: `idx = ceil(p/100 * n) - 1`, safe for any `n >= 1`.
    /// Returns `None` when `samples` is empty so missing measurements are never confused with `0`.
    fn percentiles_u64(samples: &[u64]) -> Option<PercentileStats> {
        let n = samples.len();
        if n == 0 {
            return None;
        }
        let mut s = samples.to_vec();
        s.sort_unstable();
        let rank = |p: usize| -> u64 {
            let idx = ((p * n + 99) / 100).saturating_sub(1).min(n - 1);
            s[idx]
        };
        Some(PercentileStats {
            n,
            p50: rank(50),
            p90: rank(90),
            p95: rank(95),
            p99: rank(99),
            max: s[n - 1],
        })
    }

    fn fmt_stats(samples: &[u64]) -> String {
        match Self::percentiles_u64(samples) {
            None => "n=0 (UNAVAILABLE)".to_string(),
            Some(st) => format!(
                "n={} p50={:.2} p90={:.2} p95={:.2} p99={:.2} max={:.2}ms",
                st.n,
                st.p50 as f64 / 1000.0,
                st.p90 as f64 / 1000.0,
                st.p95 as f64 / 1000.0,
                st.p99 as f64 / 1000.0,
                st.max as f64 / 1000.0
            ),
        }
    }
}

/// Routes production telemetry lifecycle events through the atomic, idempotent `DurableRecoveryLedger`
/// transition API (`recovery_events` + `recovery_blocks` in one SQLite transaction).
fn persist_telemetry_event_durably(
    durable_recovery: &DurableRecoveryLedger,
    chain_id: u64,
    session_id: i64,
    ev: &PipelineTelemetryEvent,
    durable_write_errors: &mut u64,
) {
    let record_op = |transition: &'static str, block: u64, ctx: &str, err_cnt: &mut u64| {
        let key = canonical_event_key(chain_id, block, transition, ctx);
        if let Err(e) = durable_recovery
            .record_idempotent_transition_for_chain(chain_id, session_id, &key, block, transition)
        {
            *err_cnt = err_cnt.saturating_add(1);
            error!(
                transition,
                block,
                durable_write_errors = *err_cnt,
                error = %e,
                "DurableRecoveryLedger atomic transition failed"
            );
        }
    };

    match ev {
        PipelineTelemetryEvent::BlockScanned {
            block_number,
            is_recovery,
            scan_mode: ScanMode::ExactBlock,
            ..
        } => {
            if *is_recovery {
                record_op(
                    "RECOVERY_EXACT_SCANNED",
                    *block_number,
                    "recovery_scan",
                    durable_write_errors,
                );
            } else {
                record_op(
                    "EXACT_SCANNED",
                    *block_number,
                    "realtime_scan",
                    durable_write_errors,
                );
            }
        }
        PipelineTelemetryEvent::BlockDeliveryIssue {
            kind,
            block_number,
            first_missing_block,
            unrecovered_count,
            ..
        } => match *kind {
            "BLOCK_GAP" => {
                let ctx = format!("gap_from_{first_missing_block}");
                for blk in
                    *first_missing_block..first_missing_block.saturating_add(*unrecovered_count)
                {
                    record_op("GAP_UNRECOVERED", blk, &ctx, durable_write_errors);
                }
            }
            "RECOVERY_FAILED" => {
                record_op(
                    "FAILED",
                    *block_number,
                    "recovery_issue_failed",
                    durable_write_errors,
                );
            }
            _ => {}
        },
        PipelineTelemetryEvent::RecoveryOutcome {
            block_number,
            succeeded,
            ..
        } => {
            if *succeeded {
                record_op(
                    "RECOVERED",
                    *block_number,
                    "outcome_ok",
                    durable_write_errors,
                );
            } else {
                record_op(
                    "FAILED",
                    *block_number,
                    "outcome_fail",
                    durable_write_errors,
                );
            }
        }
        PipelineTelemetryEvent::RecoveryBacklogUpdated {
            enqueued_block,
            dropped_block,
            ..
        } => {
            if let Some(blk) = enqueued_block {
                record_op("ENQUEUED", *blk, "backlog_enqueue", durable_write_errors);
            }
            if let Some(blk) = dropped_block {
                record_op("DROPPED", *blk, "backlog_drop", durable_write_errors);
            }
        }
        _ => {}
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cfg = SystemConfig::from_env()?;
    let ledger = VirtualLedger::new(&cfg.tax_db_path, &cfg.tax_csv_path)?;

    let redacted_rpc = redact_url_credentials(&cfg.rpc_url);
    let redacted_ws = cfg.ws_url.as_deref().map(redact_url_credentials);
    info!(
        rpc = %redacted_rpc,
        ws = ?redacted_ws,
        balancer_vault = %cfg.balancer_vault,
        min_net_inr = cfg.min_net_profit_inr,
        dry_run = cfg.dry_run,
        research_mode = cfg.research_mode,
        "Starting 4-Worker L2 Flash Loan Arbitrage Pipeline"
    );

    verify_balancer_flash_loan_fee(&cfg).await?;

    // Worker 1: Discovery
    let mut watchlist = discovery::discover_active_pairs(&cfg).await?;
    if watchlist.is_empty() {
        warn!("Discovery returned 0 active pairs on factories; falling back to configured TARGET_TOKENS");
        let weth = cfg.weth_address.parse()?;
        let router_a = cfg.router_a.parse()?;
        let router_b = cfg.router_b.parse()?;
        for (idx, t) in cfg.target_tokens.iter().enumerate() {
            watchlist.push(shared::types::WatchedPair {
                symbol: format!("CFG_PAIR_{idx}"),
                base_token: weth,
                quote_token: t.parse()?,
                router_a,
                router_b,
            });
        }
    }

    let (sig_tx, sig_rx) = mpsc::channel::<ArbitrageSignal>(128);
    let (sim_tx, sim_rx) = mpsc::channel::<SimulatedTrade>(64);
    let (telem_tx, mut telem_rx) = mpsc::channel::<PipelineTelemetryEvent>(512);
    let telem_counters = Arc::new(TelemetryCounters::default());
    let telemetry = (telem_tx, Arc::clone(&telem_counters));
    let (p_success_tx, p_success_rx) =
        tokio::sync::watch::channel(ledger.live_fill_rate(cfg.prior_win_rate));
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let (latest_block_tx, latest_block_rx) = tokio::sync::watch::channel(0_u64);

    // Background Telemetry Worker (non-blocking; never stalls detection or simulation)
    let durable_recovery = DurableRecoveryLedger::new(&cfg.tax_db_path)?;
    let completeness_store = DataCompletenessStore::new(&cfg.tax_db_path)?;
    let explicit_range = cfg.acquisition_from_block.zip(cfg.acquisition_to_block);
    let dataset_kind = cfg.acquisition_dataset_kind.clone();
    if let Some((from_blk, to_blk)) = explicit_range {
        match completeness_store.next_resume_block(
            BASE_MAINNET_CHAIN_ID,
            &dataset_kind,
            from_blk,
            to_blk,
        )? {
            Some(resume_from) => info!(
                from_blk,
                to_blk,
                resume_from,
                dataset_kind = %dataset_kind,
                "Startup checkpoint verified; resumable acquisition cursor ready"
            ),
            None => info!(
                from_blk,
                to_blk,
                dataset_kind = %dataset_kind,
                "Startup checkpoint indicates explicit acquisition range is already COMPLETE"
            ),
        }
    } else {
        // Fail closed on startup if the live-stream checkpoint table/status is corrupt or inaccessible.
        let _ = completeness_store
            .latest_live_stream_checkpoint(BASE_MAINNET_CHAIN_ID, &dataset_kind)?;
    }
    let checkpoint_worker = CheckpointPersistenceWorker::spawn(&cfg.tax_db_path, 256)?;
    let mon_cp_handle = checkpoint_worker.handle()?;
    let telem_latest_blk_rx = latest_block_rx.clone();
    let session_info = durable_recovery.start_session(env!("CARGO_PKG_VERSION"))?;
    if session_info.prior_unclean_sessions > 0 {
        warn!(
            session_id = session_info.session_id,
            prior_unclean_sessions = session_info.prior_unclean_sessions,
            "Detected prior UNCLEAN_INTERRUPTED session(s) on startup"
        );
    } else {
        info!(
            session_id = session_info.session_id,
            "Started clean durable recovery session"
        );
    }
    let durable_session_id = session_info.session_id;
    let telem_handle = tokio::spawn(async move {
        let mut agg = LatencyTelemetryAggregator::default();
        let mut durable_write_errors = 0_u64;
        while let Some(ev) = telem_rx.recv().await {
            persist_telemetry_event_durably(
                &durable_recovery,
                BASE_MAINNET_CHAIN_ID,
                durable_session_id,
                &ev,
                &mut durable_write_errors,
            );
            if agg.record(ev) {
                let durable_sum: DurableRecoverySummary = match durable_recovery.summary() {
                    Ok(s) => s,
                    Err(e) => {
                        durable_write_errors = durable_write_errors.saturating_add(1);
                        error!(durable_write_errors, error = %e, "DurableRecoveryLedger summary read failed");
                        DurableRecoverySummary::default()
                    }
                };
                info!(
                    ws_headers_rx = telem_counters.ws_headers_received.load(Ordering::Relaxed),
                    ws_headers_enqueued = telem_counters.ws_headers_enqueued.load(Ordering::Relaxed),
                    coalesced_headers = agg.coalesced_headers,
                    overflow_dropped_headers = agg.overflow_dropped_headers,
                    overflow_dropped_blocks = agg.overflow_dropped_blocks.len(),
                    realtime_blocks = agg.blocks_scanned_realtime,
                    recovered_blocks = agg.blocks_scanned_recovery,
                    exact_scans_ok = agg.exact_block_scans_ok,
                    latest_scans_ok = agg.latest_state_scans_ok,
                    unique_exact_blocks_ok = agg.unique_exact_blocks_ok.len(),
                    unique_exact_blocks_ok_total = agg.unique_exact_blocks_ok_total,
                    scan_failures = agg.block_scan_failures,
                    gaps = agg.block_gaps,
                    recovery_enqueued_blocks = agg.recovery_enqueued_blocks.len(),
                    recovery_queued = agg.recovery_queued,
                    recovery_in_flight = agg.recovery_in_flight,
                    recovery_backlog_total = agg.recovery_backlog_total,
                    recovery_completed = agg.recovery_succeeded_blocks.len(),
                    recovery_failed = agg.recovery_failed_blocks.len(),
                    recovery_queue_dropped_retained = agg.recovery_queue_dropped_blocks.len(),
                    recovery_queue_dropped_lifetime = agg.lifetime_recovery_queue_dropped,
                    recovery_completed_lifetime = agg.lifetime_recovery_completed,
                    recovery_failed_lifetime = agg.lifetime_recovery_failed,
                    recovery_enqueued_lifetime = agg.lifetime_recovery_enqueued,
                    recovery_attempted_blocks = agg.recovery_attempted_blocks.len(),
                    permanently_unrecovered_retained = agg.permanently_unrecovered_blocks.len(),
                    durable_observed_blocks = durable_sum.observed_blocks,
                    durable_rt_scanned_blocks = durable_sum.realtime_scanned_blocks,
                    durable_rec_scanned_blocks = durable_sum.recovery_scanned_blocks,
                    durable_rec_discovered = durable_sum.discovered,
                    durable_rec_enqueued = durable_sum.enqueued,
                    durable_rec_dropped = durable_sum.dropped,
                    durable_rec_recovered = durable_sum.recovered,
                    durable_rec_failed = durable_sum.failed,
                    durable_perm_unrecovered = durable_sum.permanently_unrecovered,
                    durable_enqueue_events = durable_sum.enqueue_events,
                    durable_drop_events = durable_sum.drop_events,
                    durable_recovery_events = durable_sum.recovery_events,
                    durable_failure_events = durable_sum.failure_events,
                    durable_exact_scan_events = durable_sum.exact_scan_events,
                    durable_write_errors = durable_write_errors,
                    dups = agg.duplicate_headers,
                    ooo = agg.out_of_order_headers,
                    rpc_req_count = agg.rpc_request_count,
                    rt_rpc_req = agg.rt_rpc_requests,
                    rec_rpc_req = agg.rec_rpc_requests,
                    sched_rt_starts = telem_counters.rt_rpc_starts.load(Ordering::Relaxed),
                    sched_rec_starts = telem_counters.rec_rpc_starts.load(Ordering::Relaxed),
                    rpc_errors = agg.rpc_errors,
                    rpc_429_errors = agg.rpc_429_errors,
                    rpc_retries = agg.rpc_retries,
                    leg1_calls_total = agg.leg1_calls_total,
                    leg1_calls_ok = agg.leg1_calls_ok,
                    leg2_calls_raw = agg.leg2_calls_raw,
                    leg2_calls_total = agg.leg2_calls_total,
                    leg2_dedup_saved = agg.leg2_calls_raw.saturating_sub(agg.leg2_calls_total),
                    leg2_calls_ok = agg.leg2_calls_ok,
                    usable_routes = agg.usable_routes,
                    raw = agg.raw_candidates,
                    prefiltered = agg.prefiltered_candidates,
                    filtered_out = agg.filtered_out,
                    filter_reasons = ?agg.filter_reasons,
                    filter_by_symbol = ?agg.filter_by_symbol,
                    filter_max_gross_wei = agg.filter_max_gross_wei,
                    filter_floor_ratio_bps = ?LatencyTelemetryAggregator::percentiles_u64(&agg.filter_floor_ratio_bps),
                    filtered_samples = ?agg.filtered_samples,
                    stale = agg.stale_signals,
                    revalidated = agg.revalidated_signals,
                    reval_rejected = agg.revalidation_rejected,
                    reval_reject_reasons = ?agg.revalidation_reject_reasons,
                    reval = %LatencyTelemetryAggregator::fmt_stats(&agg.reval_us),
                    sim_total = agg.simulated_total,
                    sim_ok = agg.simulated_approved,
                    sim_fail = agg.sim_failures,
                    sim_fail_reasons = ?agg.sim_failure_reasons,
                    sig_q_max = agg.max_signal_queue_depth,
                    sig_backpressure = agg.signal_backpressure_events,
                    sig_send_fail = agg.signal_send_failures,
                    sig_send_wait = %LatencyTelemetryAggregator::fmt_stats(&agg.signal_send_wait_us),
                    telem_attempted = telem_counters.attempted.load(Ordering::Relaxed),
                    telem_delivered = telem_counters.delivered.load(Ordering::Relaxed),
                    telem_dropped = telem_counters.dropped.load(Ordering::Relaxed),
                    ws_rx_to_consume = %LatencyTelemetryAggregator::fmt_stats(&agg.ws_rx_to_consume_us),
                    consume_to_scan = %LatencyTelemetryAggregator::fmt_stats(&agg.consume_to_scan_start_us),
                    cpu_route = %LatencyTelemetryAggregator::fmt_stats(&agg.route_compute_us),
                    cpu_prefilter = %LatencyTelemetryAggregator::fmt_stats(&agg.prefilter_us),
                    rpc_quote = %LatencyTelemetryAggregator::fmt_stats(&agg.rpc_quote_us),
                    rate_sleep = %LatencyTelemetryAggregator::fmt_stats(&agg.rate_limit_sleep_us),
                    sem_wait = %LatencyTelemetryAggregator::fmt_stats(&agg.semaphore_wait_us),
                    rt_sem_wait = %LatencyTelemetryAggregator::fmt_stats(&agg.realtime_semaphore_wait_us),
                    rec_sem_wait = %LatencyTelemetryAggregator::fmt_stats(&agg.recovery_semaphore_wait_us),
                    leg1_wall = %LatencyTelemetryAggregator::fmt_stats(&agg.leg1_batch_wall_us),
                    leg2_wall = %LatencyTelemetryAggregator::fmt_stats(&agg.leg2_batch_wall_us),
                    scan_wall = %LatencyTelemetryAggregator::fmt_stats(&agg.total_scan_wall_us),
                    req_interval = %LatencyTelemetryAggregator::fmt_stats(&agg.rpc_request_start_interval_us),
                    sig_q_wait = %LatencyTelemetryAggregator::fmt_stats(&agg.signal_queue_wait_us),
                    sim = %LatencyTelemetryAggregator::fmt_stats(&agg.sim_us),
                    total_ws = %LatencyTelemetryAggregator::fmt_stats(&agg.total_header_to_sim_us),
                    "Pipeline integrity & stage latency telemetry"
                );
            }
        }
        // Final queue-drain flush and two-way reconciliation on clean shutdown
        if let Err(e) = durable_recovery.finish_session_clean(durable_session_id) {
            durable_write_errors = durable_write_errors.saturating_add(1);
            error!(durable_session_id, durable_write_errors, error = %e, "Failed to mark durable session CLEAN_SHUTDOWN");
        }
        let (mem_exact, mem_enq, mem_rec, mem_fail) =
            agg.session_unique_counts(BASE_MAINNET_CHAIN_ID);
        match durable_recovery.reconcile_in_memory(
            BASE_MAINNET_CHAIN_ID,
            durable_session_id,
            Some(mem_exact),
            Some(mem_enq),
            Some(mem_rec),
            Some(mem_fail),
        ) {
            Ok(rec) if !rec.in_sync => {
                warn!(
                    durable_session_id,
                    discrepancies = ?rec.discrepancies,
                    "Durable/in-memory shutdown reconciliation detected discrepancy (durable data preserved)"
                );
            }
            Ok(_) => {
                info!(
                    durable_session_id,
                    "Durable/in-memory shutdown reconciliation in_sync=true"
                );
            }
            Err(e) => {
                durable_write_errors = durable_write_errors.saturating_add(1);
                error!(durable_session_id, durable_write_errors, error = %e, "Durable/in-memory shutdown reconciliation failed");
            }
        }
        let final_durable = match durable_recovery.summary() {
            Ok(s) => s,
            Err(e) => {
                durable_write_errors = durable_write_errors.saturating_add(1);
                error!(durable_write_errors, error = %e, "DurableRecoveryLedger final summary read failed");
                DurableRecoverySummary::default()
            }
        };
        let trailing_latest_blk = *telem_latest_blk_rx.borrow();
        let report_opt = run_shutdown_persistence_sequence(
            checkpoint_worker,
            &completeness_store,
            BASE_MAINNET_CHAIN_ID,
            &dataset_kind,
            &agg,
            trailing_latest_blk,
            explicit_range,
        )?;
        if let Some(report) = report_opt {
            info!(completeness_report = %report.summary_line(), "Phase 0.7.0 session completeness report persisted");
        } else {
            info!("Phase 0.7.0 session completeness report: no scheduled blocks observed");
        }
        info!(
            exact_scans_ok = agg.exact_block_scans_ok,
            durable_observed_blocks = final_durable.observed_blocks,
            durable_rt_scanned_blocks = final_durable.realtime_scanned_blocks,
            durable_perm_unrecovered = final_durable.permanently_unrecovered,
            durable_exact_scan_events = final_durable.exact_scan_events,
            durable_write_errors,
            "Telemetry worker drained queue and exited cleanly"
        );
        if durable_write_errors > 0 {
            anyhow::bail!(
                "Telemetry worker encountered {durable_write_errors} durable write error(s)"
            );
        }
        Ok::<(), anyhow::Error>(())
    });

    // Worker 2: Monitor
    let mon_cfg = cfg.clone();
    let mon_telem = Some(telemetry.clone());
    let mon_handle = tokio::spawn(async move {
        if let Err(e) = monitor::run_monitor(
            mon_cfg,
            watchlist,
            sig_tx,
            shutdown_rx,
            latest_block_tx,
            mon_telem,
            Some(mon_cp_handle),
        )
        .await
        {
            error!("Monitor worker exited with error: {e:#}");
            return Err(e);
        }
        Ok::<(), anyhow::Error>(())
    });

    // Worker 3: Simulator
    let sim_cfg = cfg.clone();
    let sim_blk_rx = latest_block_rx.clone();
    let sim_telem = Some(telemetry);
    let sim_handle = tokio::spawn(async move {
        if let Err(e) =
            simulator::run_simulator(sim_cfg, sig_rx, sim_tx, p_success_rx, sim_blk_rx, sim_telem)
                .await
        {
            error!("Simulator worker exited: {e:#}");
        }
    });

    // Worker 4: Executor
    let exec_cfg = cfg.clone();
    let exec_handle = tokio::spawn(async move {
        if let Err(e) = executor::run_executor(
            exec_cfg,
            ledger,
            sim_rx,
            p_success_tx,
            shutdown_tx,
            latest_block_rx,
        )
        .await
        {
            error!("Executor worker exited: {e:#}");
        }
    });

    let (mon_res, _sim_res, _exec_res, telem_res) =
        tokio::try_join!(mon_handle, sim_handle, exec_handle, telem_handle)?;
    mon_res?;
    telem_res?;
    Ok(())
}

/// Drains all pending checkpoint writes before evaluating and persisting the final
/// completeness report, propagating any checkpoint drain or report-save failure.
fn run_shutdown_persistence_sequence(
    checkpoint_worker: CheckpointPersistenceWorker,
    completeness_store: &DataCompletenessStore,
    chain_id: u64,
    dataset_kind: &str,
    agg: &LatencyTelemetryAggregator,
    trailing_latest_block: u64,
    explicit_range: Option<(u64, u64)>,
) -> Result<Option<ChainCompletenessReport>> {
    let cp_stats = checkpoint_worker.shutdown_and_drain()?;
    info!(
        persisted_blocks = cp_stats.persisted_blocks,
        queue_full_events = cp_stats.queue_full_events,
        last_contiguous_block = ?cp_stats.last_contiguous_block,
        "CheckpointPersistenceWorker drained cleanly"
    );
    build_and_persist_session_completeness_report_with_range(
        completeness_store,
        chain_id,
        dataset_kind,
        agg,
        trailing_latest_block,
        explicit_range,
    )
}

/// Builds, checkpoints, and persists the Phase 0.7.0 `ChainCompletenessReport` using the explicit
/// scheduled block window (including leading gaps from `first_missing_block`/`expected_block` and
/// trailing gaps up to `trailing_latest_block`), real delayed/unrecovered sets, and classified failures.
#[cfg(test)]
fn build_and_persist_session_completeness_report(
    store: &DataCompletenessStore,
    chain_id: u64,
    dataset_kind: &str,
    agg: &LatencyTelemetryAggregator,
    trailing_latest_block: u64,
) -> Result<Option<ChainCompletenessReport>> {
    build_and_persist_session_completeness_report_with_range(
        store,
        chain_id,
        dataset_kind,
        agg,
        trailing_latest_block,
        None,
    )
}

fn build_and_persist_session_completeness_report_with_range(
    store: &DataCompletenessStore,
    chain_id: u64,
    dataset_kind: &str,
    agg: &LatencyTelemetryAggregator,
    trailing_latest_block: u64,
    explicit_range: Option<(u64, u64)>,
) -> Result<Option<ChainCompletenessReport>> {
    let (from_blk, mut to_blk, range_source) = match explicit_range {
        Some((from_b, to_b)) => (from_b, to_b, RangeSource::ExplicitlyRequested),
        None => {
            let Some(from_b) = agg.scheduled_from_block else {
                return Ok(None);
            };
            (
                from_b,
                agg.scheduled_to_block.unwrap_or(from_b),
                RangeSource::ObservedSessionWindow,
            )
        }
    };
    if explicit_range.is_none() && trailing_latest_block > to_blk {
        to_blk = trailing_latest_block;
    }

    let obs_blks: BTreeSet<u64> = agg
        .session_exact_scanned
        .range((chain_id, 0)..=(chain_id, u64::MAX))
        .map(|&(_, b)| b)
        .collect();

    for &blk in obs_blks.range(from_blk..=to_blk) {
        store.mark_block_completed(chain_id, dataset_kind, from_blk, to_blk, blk)?;
    }

    let cov = BlockCoverageMetrics::from_observed_sets(
        chain_id,
        from_blk,
        to_blk,
        &obs_blks,
        &agg.session_delayed_blocks,
        &agg.session_unrecovered_blocks,
    )?;
    let report = ChainCompletenessReport::evaluate_with_range_source(
        dataset_kind,
        range_source,
        cov,
        agg.session_failures.clone(),
        DataProvenance::HistoricallyObserved,
    );
    store.save_report(&report)?;
    Ok(Some(report))
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::types::SwapLegSpec;

    #[test]
    fn test_percentiles_small_and_empty_samples() {
        assert_eq!(LatencyTelemetryAggregator::percentiles_u64(&[]), None);

        let one = LatencyTelemetryAggregator::percentiles_u64(&[420]).unwrap();
        assert_eq!(
            one,
            PercentileStats {
                n: 1,
                p50: 420,
                p90: 420,
                p95: 420,
                p99: 420,
                max: 420,
            }
        );

        let vals: Vec<u64> = (1..=100).collect();
        let st = LatencyTelemetryAggregator::percentiles_u64(&vals).unwrap();
        assert_eq!(st.n, 100);
        assert_eq!(st.p50, 50);
        assert_eq!(st.p90, 90);
        assert_eq!(st.p95, 95);
        assert_eq!(st.p99, 99);
        assert_eq!(st.max, 100);
    }

    #[test]
    fn test_telemetry_drop_accounting_and_stage_aggregation() {
        // 1-slot bounded channel drops 2nd event without blocking
        let (tx, _rx) = mpsc::channel::<PipelineTelemetryEvent>(1);
        let counters = Arc::new(TelemetryCounters::default());
        let ev = PipelineTelemetryEvent::SignalStale {
            block_number: 100,
            latest_block: 105,
            reason: "STALE_BLOCK_AGE",
        };
        for e in [ev.clone(), ev] {
            counters.record_attempt();
            if tx.try_send(e).is_ok() {
                counters.record_delivered();
            } else {
                counters.record_dropped();
            }
        }
        assert_eq!(counters.attempted.load(Ordering::Relaxed), 2);
        assert_eq!(counters.delivered.load(Ordering::Relaxed), 1);
        assert_eq!(counters.dropped.load(Ordering::Relaxed), 1);

        let mut agg = LatencyTelemetryAggregator::default();
        assert!(agg.record(PipelineTelemetryEvent::BlockScanned {
            block_number: 100,
            pairs: 4,
            is_recovery: false,
            scan_mode: ScanMode::LatestState,
            ws_rx_to_consume_us: None, // HTTP mode -> missing, not 0
            consume_to_scan_start_us: 10,
            rpc_quote_us: 25_000,
            rate_limit_sleep_us: 120_000,
            semaphore_wait_us: 200,
            leg1_batch_wall_us: 15_000,
            leg2_batch_wall_us: 10_000,
            total_scan_wall_us: 26_000,
            rpc_request_count: 2,
            rpc_request_start_interval_us: vec![120_000],
            route_compute_us: 450,
            prefilter_us: 5,
            leg1_calls_total: 10,
            leg1_calls_ok: 8,
            leg2_calls_raw: 10,
            leg2_calls_total: 8,
            leg2_calls_ok: 6,
            usable_routes: 6,
            raw_candidates: 2,
            prefiltered_candidates: 1,
            best_spread_bps: -1.5,
        }));
        assert_eq!(agg.exact_block_scans_ok, 0);
        assert_eq!(agg.latest_state_scans_ok, 1);
        assert_eq!(agg.unique_exact_blocks_ok.len(), 0);
        assert_eq!(agg.ws_rx_to_consume_us.len(), 0);
        assert_eq!(
            LatencyTelemetryAggregator::percentiles_u64(&agg.ws_rx_to_consume_us),
            None
        );
        assert_eq!(
            LatencyTelemetryAggregator::percentiles_u64(&agg.route_compute_us)
                .unwrap()
                .p50,
            450
        );

        agg.record(PipelineTelemetryEvent::BlockDeliveryIssue {
            kind: "QUEUE_OVERFLOW_DROPPED",
            block_number: 101,
            expected_block: 101,
            first_missing_block: 101,
            missing_count: 1,
            unrecovered_count: 0,
        });
        agg.record(PipelineTelemetryEvent::HeadersCoalesced {
            skipped_count: 3,
            latest_block_number: 105,
        });
        assert_eq!(agg.overflow_dropped_headers, 1);
        assert_eq!(agg.overflow_dropped_blocks.len(), 1);
        assert_eq!(agg.permanently_unrecovered_blocks.len(), 0);
        assert_eq!(agg.coalesced_headers, 3);

        agg.record(PipelineTelemetryEvent::SignalStale {
            block_number: 100,
            latest_block: 104,
            reason: "STALE_BLOCK_AGE",
        });
        agg.record(PipelineTelemetryEvent::SignalQueued {
            queue_depth: 128,
            queue_capacity: 128,
            backpressure: true,
            send_wait_us: 15,
            send_failed: false,
        });
        assert_eq!(agg.stale_signals, 1);
        assert_eq!(agg.signal_backpressure_events, 1);
        assert_eq!(agg.max_signal_queue_depth, 128);
    }

    #[test]
    fn test_single_overflow_drop_then_gap_recovery_no_double_count() {
        let mut agg = LatencyTelemetryAggregator::default();
        // Block 101 dropped at queue overflow, then block 102 triggers BLOCK_GAP for 101
        agg.record(PipelineTelemetryEvent::BlockDeliveryIssue {
            kind: "QUEUE_OVERFLOW_DROPPED",
            block_number: 101,
            expected_block: 101,
            first_missing_block: 101,
            missing_count: 1,
            unrecovered_count: 0,
        });
        agg.record(PipelineTelemetryEvent::BlockDeliveryIssue {
            kind: "BLOCK_GAP",
            block_number: 102,
            expected_block: 101,
            first_missing_block: 101,
            missing_count: 1,
            unrecovered_count: 0,
        });
        agg.record(PipelineTelemetryEvent::RecoveryOutcome {
            block_number: 101,
            succeeded: true,
            failure_kind: None,
            error_summary: None,
        });
        assert_eq!(agg.overflow_dropped_headers, 1);
        assert_eq!(agg.overflow_dropped_blocks.len(), 1);
        assert_eq!(agg.recovery_attempted_blocks.len(), 1);
        assert_eq!(agg.recovery_succeeded_blocks.len(), 1);
        assert_eq!(agg.recovery_failed_blocks.len(), 0);
        assert_eq!(agg.permanently_unrecovered_blocks.len(), 0);
    }

    #[test]
    fn test_multi_overflow_drop_then_gap_detection() {
        let mut agg = LatencyTelemetryAggregator::default();
        for blk in 201..=202 {
            agg.record(PipelineTelemetryEvent::BlockDeliveryIssue {
                kind: "QUEUE_OVERFLOW_DROPPED",
                block_number: blk,
                expected_block: blk,
                first_missing_block: blk,
                missing_count: 1,
                unrecovered_count: 0,
            });
        }
        agg.record(PipelineTelemetryEvent::BlockDeliveryIssue {
            kind: "BLOCK_GAP",
            block_number: 203,
            expected_block: 201,
            first_missing_block: 201,
            missing_count: 2,
            unrecovered_count: 0,
        });
        agg.record(PipelineTelemetryEvent::RecoveryOutcome {
            block_number: 201,
            succeeded: true,
            failure_kind: None,
            error_summary: None,
        });
        agg.record(PipelineTelemetryEvent::BlockDeliveryIssue {
            kind: "RECOVERY_FAILED",
            block_number: 202,
            expected_block: 202,
            first_missing_block: 202,
            missing_count: 1,
            unrecovered_count: 1,
        });
        agg.record(PipelineTelemetryEvent::RecoveryOutcome {
            block_number: 202,
            succeeded: false,
            failure_kind: None,
            error_summary: None,
        });
        assert_eq!(agg.overflow_dropped_headers, 2);
        assert_eq!(agg.recovery_attempted_blocks.len(), 2);
        assert_eq!(agg.recovery_succeeded_blocks.len(), 1);
        assert_eq!(agg.recovery_failed_blocks.len(), 1);
        assert_eq!(agg.permanently_unrecovered_blocks, BTreeSet::from([202]));
    }

    #[test]
    fn test_coalesced_headers_full_and_partial_recovery() {
        // Case 1: Coalesced 2 headers (301, 302) when 303 arrives -> both recover
        let mut full = LatencyTelemetryAggregator::default();
        full.record(PipelineTelemetryEvent::HeadersCoalesced {
            skipped_count: 2,
            latest_block_number: 303,
        });
        full.record(PipelineTelemetryEvent::BlockDeliveryIssue {
            kind: "BLOCK_GAP",
            block_number: 303,
            expected_block: 301,
            first_missing_block: 301,
            missing_count: 2,
            unrecovered_count: 0,
        });
        full.record(PipelineTelemetryEvent::RecoveryOutcome {
            block_number: 301,
            succeeded: true,
            failure_kind: None,
            error_summary: None,
        });
        full.record(PipelineTelemetryEvent::RecoveryOutcome {
            block_number: 302,
            succeeded: true,
            failure_kind: None,
            error_summary: None,
        });
        assert_eq!(full.coalesced_headers, 2);
        assert_eq!(full.recovery_succeeded_blocks.len(), 2);
        assert_eq!(full.permanently_unrecovered_blocks.len(), 0);

        // Case 2: Coalesced 2 headers (401, 402) -> 401 succeeds, 402 fails
        let mut partial = LatencyTelemetryAggregator::default();
        partial.record(PipelineTelemetryEvent::HeadersCoalesced {
            skipped_count: 2,
            latest_block_number: 403,
        });
        partial.record(PipelineTelemetryEvent::BlockDeliveryIssue {
            kind: "BLOCK_GAP",
            block_number: 403,
            expected_block: 401,
            first_missing_block: 401,
            missing_count: 2,
            unrecovered_count: 0,
        });
        partial.record(PipelineTelemetryEvent::RecoveryOutcome {
            block_number: 401,
            succeeded: true,
            failure_kind: None,
            error_summary: None,
        });
        partial.record(PipelineTelemetryEvent::RecoveryOutcome {
            block_number: 402,
            succeeded: false,
            failure_kind: None,
            error_summary: None,
        });
        assert_eq!(partial.coalesced_headers, 2);
        assert_eq!(partial.recovery_succeeded_blocks, BTreeSet::from([401]));
        assert_eq!(partial.recovery_failed_blocks, BTreeSet::from([402]));
        assert_eq!(
            partial.permanently_unrecovered_blocks,
            BTreeSet::from([402])
        );
    }

    #[test]
    fn test_gap_exceeding_max_recovery_and_mixed_reconciliation() {
        // Gap of 5 blocks (501..=505) when 506 arrives:
        // 501, 502 are unrecovered beyond MAX_RECOVERY_BLOCKS_PER_GAP (3)
        // 503, 504, 505 are attempted; 503 & 504 succeed, 505 fails.
        // Also 501 and 503 were earlier reported as QUEUE_OVERFLOW_DROPPED, and 504 was coalesced.
        let mut agg = LatencyTelemetryAggregator::default();
        for blk in [501, 503] {
            agg.record(PipelineTelemetryEvent::BlockDeliveryIssue {
                kind: "QUEUE_OVERFLOW_DROPPED",
                block_number: blk,
                expected_block: blk,
                first_missing_block: blk,
                missing_count: 1,
                unrecovered_count: 0,
            });
        }
        agg.record(PipelineTelemetryEvent::HeadersCoalesced {
            skipped_count: 1,
            latest_block_number: 506,
        });
        agg.record(PipelineTelemetryEvent::BlockDeliveryIssue {
            kind: "BLOCK_GAP",
            block_number: 506,
            expected_block: 501,
            first_missing_block: 501,
            missing_count: 5,
            unrecovered_count: 2,
        });
        agg.record(PipelineTelemetryEvent::RecoveryOutcome {
            block_number: 503,
            succeeded: true,
            failure_kind: None,
            error_summary: None,
        });
        agg.record(PipelineTelemetryEvent::RecoveryOutcome {
            block_number: 504,
            succeeded: true,
            failure_kind: None,
            error_summary: None,
        });
        agg.record(PipelineTelemetryEvent::RecoveryOutcome {
            block_number: 505,
            succeeded: false,
            failure_kind: None,
            error_summary: None,
        });
        agg.record(PipelineTelemetryEvent::BlockDeliveryIssue {
            kind: "RECOVERY_FAILED",
            block_number: 505,
            expected_block: 505,
            first_missing_block: 505,
            missing_count: 1,
            unrecovered_count: 1,
        });
        agg.record(PipelineTelemetryEvent::RpcBatchResult {
            rpc_errors: 2,
            rate_limit_429s: 1,
            retries: 1,
            failure_kinds: vec![
                DataFailureKind::RateLimited,
                DataFailureKind::TransportError,
            ],
            sample_error: None,
        });

        assert_eq!(agg.overflow_dropped_headers, 2);
        assert_eq!(agg.coalesced_headers, 1);
        assert_eq!(
            agg.recovery_attempted_blocks,
            BTreeSet::from([503, 504, 505])
        );
        assert_eq!(agg.recovery_succeeded_blocks, BTreeSet::from([503, 504]));
        assert_eq!(agg.recovery_failed_blocks, BTreeSet::from([505]));
        // Exact once: 501, 502 (beyond cap) + 505 (recovery failed); 503 & 504 excluded because recovered
        assert_eq!(
            agg.permanently_unrecovered_blocks,
            BTreeSet::from([501, 502, 505])
        );
        assert_eq!(agg.rpc_errors, 2);
        assert_eq!(agg.rpc_429_errors, 1);
        assert_eq!(agg.rpc_retries, 1);
    }

    #[test]
    fn test_snapshot_ordering_quote_coverage_and_recovery_backlog() {
        let mut agg = LatencyTelemetryAggregator::default();
        // 19 realtime blocks
        for blk in 1..=19 {
            let _ = agg.record(PipelineTelemetryEvent::BlockScanned {
                block_number: blk,
                pairs: 10,
                is_recovery: false,
                scan_mode: ScanMode::ExactBlock,
                ws_rx_to_consume_us: Some(100),
                consume_to_scan_start_us: 10,
                rpc_quote_us: 1000,
                rate_limit_sleep_us: 120,
                semaphore_wait_us: 5,
                leg1_batch_wall_us: 600,
                leg2_batch_wall_us: 400,
                total_scan_wall_us: 1200,
                rpc_request_count: 2,
                rpc_request_start_interval_us: vec![120_000],
                route_compute_us: 500,
                prefilter_us: 2,
                leg1_calls_total: 20,
                leg1_calls_ok: 18,
                leg2_calls_raw: 20,
                leg2_calls_total: 18,
                leg2_calls_ok: 15,
                usable_routes: 15,
                raw_candidates: 0,
                prefiltered_candidates: 0,
                best_spread_bps: -2.0,
            });
        }
        // Duplicate scan for block 19 must not inflate unique_exact_blocks_ok
        // 20th scan is a recovery block: BlockScanned(is_recovery=true) must NOT trigger snapshot before RecoveryOutcome!
        let trigger_on_scan = agg.record(PipelineTelemetryEvent::BlockScanned {
            block_number: 18,
            pairs: 10,
            is_recovery: true,
            scan_mode: ScanMode::ExactBlock,
            ws_rx_to_consume_us: None,
            consume_to_scan_start_us: 0,
            rpc_quote_us: 1000,
            rate_limit_sleep_us: 120,
            semaphore_wait_us: 5,
            leg1_batch_wall_us: 600,
            leg2_batch_wall_us: 400,
            total_scan_wall_us: 1200,
            rpc_request_count: 2,
            rpc_request_start_interval_us: vec![],
            route_compute_us: 500,
            prefilter_us: 2,
            leg1_calls_total: 20,
            leg1_calls_ok: 10,
            leg2_calls_raw: 12,
            leg2_calls_total: 10,
            leg2_calls_ok: 4,
            usable_routes: 4,
            raw_candidates: 0,
            prefiltered_candidates: 0,
            best_spread_bps: -3.0,
        });
        assert!(!trigger_on_scan);

        let trigger_on_outcome = agg.record(PipelineTelemetryEvent::RecoveryOutcome {
            block_number: 18,
            succeeded: true,
            failure_kind: None,
            error_summary: None,
        });
        assert!(trigger_on_outcome);
        assert_eq!(agg.blocks_scanned_recovery, 1);
        assert_eq!(agg.recovery_succeeded_blocks.len(), 1);
        assert_eq!(agg.unique_exact_blocks_ok.len(), 19); // block 18 already scanned, no duplicate count
        assert_eq!(agg.leg1_calls_total, 20 * 20);
        assert_eq!(agg.leg1_calls_ok, 19 * 18 + 10);
        assert_eq!(agg.leg2_calls_total, 19 * 18 + 10);
        assert_eq!(agg.leg2_calls_ok, 19 * 15 + 4);
        assert_eq!(agg.usable_routes, 19 * 15 + 4);

        agg.record(PipelineTelemetryEvent::RecoveryBacklogUpdated {
            enqueued_block: Some(900),
            dropped_block: None,
            queued: 1,
            in_flight: 0,
            backlog_total: 1,
        });
        agg.record(PipelineTelemetryEvent::RecoveryBacklogUpdated {
            enqueued_block: None,
            dropped_block: Some(901),
            queued: 1,
            in_flight: 1,
            backlog_total: 2,
        });
        assert_eq!(agg.recovery_enqueued_blocks, BTreeSet::from([900]));
        assert_eq!(agg.recovery_queue_dropped_blocks, BTreeSet::from([901]));
        assert_eq!(agg.recovery_queued, 1);
        assert_eq!(agg.recovery_in_flight, 1);
        assert_eq!(agg.recovery_backlog_total, 2);
        assert!(agg.permanently_unrecovered_blocks.contains(&901));
    }

    #[test]
    fn test_recovery_queue_drop_accounting_and_reconciliation() {
        let mut agg = LatencyTelemetryAggregator::default();

        // 1. Queue-full drop + duplicate drop notification -> deduplicated, distinct from RPC failures
        for _ in 0..2 {
            agg.record(PipelineTelemetryEvent::RecoveryBacklogUpdated {
                enqueued_block: None,
                dropped_block: Some(800),
                queued: 256,
                in_flight: 1,
                backlog_total: 257,
            });
        }
        agg.record(PipelineTelemetryEvent::RecoveryBacklogUpdated {
            enqueued_block: None,
            dropped_block: Some(801),
            queued: 256,
            in_flight: 1,
            backlog_total: 257,
        });
        // 802 overlaps with BLOCK_GAP unrecovered range
        agg.record(PipelineTelemetryEvent::BlockDeliveryIssue {
            kind: "BLOCK_GAP",
            block_number: 805,
            expected_block: 802,
            first_missing_block: 802,
            missing_count: 3,
            unrecovered_count: 1,
        });
        agg.record(PipelineTelemetryEvent::RecoveryBacklogUpdated {
            enqueued_block: None,
            dropped_block: Some(802),
            queued: 256,
            in_flight: 1,
            backlog_total: 257,
        });
        assert_eq!(
            agg.recovery_queue_dropped_blocks,
            BTreeSet::from([800, 801, 802])
        );
        assert_eq!(agg.recovery_failed_blocks.len(), 0);
        assert_eq!(
            agg.permanently_unrecovered_blocks,
            BTreeSet::from([800, 801, 802])
        );

        // 2. 800 subsequently recovered -> removed from dropped & permanently unrecovered
        agg.record(PipelineTelemetryEvent::RecoveryOutcome {
            block_number: 800,
            succeeded: true,
            failure_kind: None,
            error_summary: None,
        });
        assert_eq!(
            agg.recovery_queue_dropped_blocks,
            BTreeSet::from([801, 802])
        );
        assert_eq!(
            agg.permanently_unrecovered_blocks,
            BTreeSet::from([801, 802])
        );

        // 3. 801 subsequently exact-scanned -> removed from dropped & permanently unrecovered
        agg.record(PipelineTelemetryEvent::BlockScanned {
            block_number: 801,
            pairs: 4,
            is_recovery: false,
            scan_mode: ScanMode::ExactBlock,
            ws_rx_to_consume_us: Some(100),
            consume_to_scan_start_us: 10,
            rpc_quote_us: 1000,
            rate_limit_sleep_us: 120,
            semaphore_wait_us: 5,
            leg1_batch_wall_us: 500,
            leg2_batch_wall_us: 500,
            total_scan_wall_us: 1100,
            rpc_request_count: 2,
            rpc_request_start_interval_us: vec![],
            route_compute_us: 100,
            prefilter_us: 1,
            leg1_calls_total: 10,
            leg1_calls_ok: 10,
            leg2_calls_raw: 12,
            leg2_calls_total: 10,
            leg2_calls_ok: 10,
            usable_routes: 10,
            raw_candidates: 0,
            prefiltered_candidates: 0,
            best_spread_bps: -1.0,
        });
        assert_eq!(agg.recovery_queue_dropped_blocks, BTreeSet::from([802]));
        assert_eq!(agg.permanently_unrecovered_blocks, BTreeSet::from([802]));
    }

    #[test]
    fn test_candidate_rejection_breakdown_aggregation() {
        let mut agg = LatencyTelemetryAggregator::default();
        agg.record(PipelineTelemetryEvent::SignalFilteredOut {
            block_number: 10,
            symbol: "CFG_0".to_string(),
            direction_label: "AeroCL->V3",
            base_token: Address::repeat_byte(0x01),
            quote_token: Address::repeat_byte(0x02),
            leg1: SwapLegSpec {
                kind: shared::types::DexKind::AerodromeCL,
                router: Address::repeat_byte(0x03),
                factory: Address::ZERO,
                fee_or_tick_spacing: 100,
                stable: false,
            },
            leg2: SwapLegSpec {
                kind: shared::types::DexKind::UniswapV3,
                router: Address::repeat_byte(0x04),
                factory: Address::ZERO,
                fee_or_tick_spacing: 100,
                stable: false,
            },
            loan_wei: 10_000_000_000_000_000,
            expected_final_wei: 10_002_500_000_000_000,
            reason: "BELOW_LOWER_BOUND_FLOOR",
            gross_wei: 2_500_000_000_000,
            min_cost_floor_wei: 5_000_000_000_000,
            prefilter_us: 2,
        });
        agg.record(PipelineTelemetryEvent::SignalFilteredOut {
            block_number: 11,
            symbol: "CFG_5".to_string(),
            direction_label: "V3->AeroCL",
            base_token: Address::repeat_byte(0x01),
            quote_token: Address::repeat_byte(0x05),
            leg1: SwapLegSpec {
                kind: shared::types::DexKind::UniswapV3,
                router: Address::repeat_byte(0x04),
                factory: Address::ZERO,
                fee_or_tick_spacing: 500,
                stable: false,
            },
            leg2: SwapLegSpec {
                kind: shared::types::DexKind::AerodromeCL,
                router: Address::repeat_byte(0x03),
                factory: Address::ZERO,
                fee_or_tick_spacing: 1,
                stable: false,
            },
            loan_wei: 10_000_000_000_000_000,
            expected_final_wei: 10_004_000_000_000_000,
            reason: "BELOW_LOWER_BOUND_FLOOR",
            gross_wei: 4_000_000_000_000,
            min_cost_floor_wei: 5_000_000_000_000,
            prefilter_us: 3,
        });
        assert_eq!(agg.filtered_out, 2);
        assert_eq!(agg.filtered_samples.len(), 2);
        assert_eq!(agg.filter_reasons.get("BELOW_LOWER_BOUND_FLOOR"), Some(&2));
        assert_eq!(agg.filter_by_symbol.get("CFG_0"), Some(&1));
        assert_eq!(agg.filter_by_symbol.get("CFG_5"), Some(&1));
        assert_eq!(agg.filter_max_gross_wei, 4_000_000_000_000);
        let ratio_st =
            LatencyTelemetryAggregator::percentiles_u64(&agg.filter_floor_ratio_bps).unwrap();
        assert_eq!(ratio_st.p50, 5000);
        assert_eq!(ratio_st.max, 8000);
    }

    #[test]
    fn test_balancer_fee_gate_hardening() {
        // Exact match on Base Mainnet (8453) passes in both dry_run and live mode
        assert!(validate_balancer_fee_state(8453, U256::ZERO, 0, false).is_ok());
        assert!(
            validate_balancer_fee_state(8453, U256::from(BALANCER_PCT_PER_BPS), 1, false).is_ok()
        );

        // Fractional fee < 1 bps (e.g. 1e12 = 0.01 bps) must NOT truncate to 0 -> fails closed in live mode
        let fractional = U256::from(1_000_000_000_000_u128);
        assert!(validate_balancer_fee_state(8453, fractional, 0, false).is_err());
        assert!(validate_balancer_fee_state(8453, fractional, 0, true).is_ok());

        // Wrong chain ID (e.g. Ethereum mainnet 1) fails closed in live mode
        assert!(validate_balancer_fee_state(1, U256::ZERO, 0, false).is_err());
        assert!(validate_balancer_fee_state(1, U256::ZERO, 0, true).is_ok());
    }

    #[test]
    fn test_replay_candidate_through_cost_model_and_missing_data() {
        let rec = FilteredCandidateRecord {
            block_number: 73248952,
            symbol: "CFG_0".to_string(),
            direction_label: "AeroCL->V3".to_string(),
            base_token: Address::repeat_byte(0x01),
            quote_token: Address::repeat_byte(0x02),
            leg1: SwapLegSpec {
                kind: shared::types::DexKind::AerodromeCL,
                router: Address::repeat_byte(0x03),
                factory: Address::ZERO,
                fee_or_tick_spacing: 100,
                stable: false,
            },
            leg2: SwapLegSpec {
                kind: shared::types::DexKind::UniswapV3,
                router: Address::repeat_byte(0x04),
                factory: Address::ZERO,
                fee_or_tick_spacing: 100,
                stable: false,
            },
            loan_wei: 10_000_000_000_000_000,
            expected_final_wei: 10_000_735_042_753_885,
            reason: "BELOW_LOWER_BOUND_FLOOR".to_string(),
            gross_wei: 735_042_753_885,
            min_cost_floor_wei: 4_944_961_240_310,
            ratio_bps: 1486,
            prefilter_us: 0,
        };
        let full = replay_candidate_through_cost_model(
            &rec,
            Some(350_000 * 5_000_000),
            Some(100_000_000_000),
            0,
            123_000.0,
            1.0,
        );
        assert!(!full.missing_data);
        assert_eq!(full.meets_target, Some(false));
        assert!(full.net_inr.unwrap() < 0.0);

        let missing = replay_candidate_through_cost_model(
            &rec,
            Some(1_000_000_000_000),
            None,
            0,
            123_000.0,
            1.0,
        );
        assert!(missing.missing_data);
        assert_eq!(missing.net_inr, None);
        assert_eq!(missing.meets_target, None);
    }

    #[test]
    fn test_prefilter_never_rejects_simulator_approved_under_same_rate() {
        let loan_sizes = [
            5_000_000_000_000_000_u128,
            10_000_000_000_000_000,
            50_000_000_000_000_000,
            250_000_000_000_000_000,
            1_000_000_000_000_000_000,
        ];
        let rates = [100_000.0_f64, 123_000.0, 200_000.0, 300_000.0];
        let gas_costs = [
            100_000_000_000_u128, // exact L2 prefilter floor
            1_850_000_000_000,    // 350k * 0.005 gwei + 1e11 L1
            10_000_000_000_000,   // high L2+L1
            50_000_000_000_000,   // spike
        ];
        let flash_fees_bps = [0_u128, 1, 5, 9];

        for &loan_wei in &loan_sizes {
            for &eth_inr in &rates {
                for &sim_gas_wei in &gas_costs {
                    for &flash_bps in &flash_fees_bps {
                        let flash_wei = (loan_wei * flash_bps) / 10_000;
                        let min_gross_for_1_inr =
                            ((1.0_f64 / shared::tax::POST_TAX_RETENTION) / eth_inr * 1e18_f64)
                                .ceil() as u128;
                        let exact_threshold_gross = sim_gas_wei + flash_wei + min_gross_for_1_inr;

                        for delta in [-1_i128, 0, 1, 500_000_000_000] {
                            let gross = (exact_threshold_gross as i128 + delta).max(0) as u128;
                            let sim_eval = shared::tax::evaluate_inr_profitability(
                                loan_wei,
                                loan_wei + gross,
                                flash_bps,
                                true,
                                60,
                                sim_gas_wei,
                                eth_inr,
                                1.0,
                            );
                            let pre = monitor::evaluate_cheap_prefilter(
                                loan_wei,
                                loan_wei + gross,
                                1.0,
                                Some(eth_inr),
                                100_000,
                                1_000_000,
                            );
                            if sim_eval.meets_target {
                                assert!(
                                    pre.passed,
                                    "prefilter rejected simulator-approved candidate: loan={loan_wei}, eth_inr={eth_inr}, gas={sim_gas_wei}, flash_bps={flash_bps}, gross={gross}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn test_recovery_accounting_reconciliation_after_retention_eviction() {
        // Exercise production LatencyTelemetryAggregator::record() with a 3-block retention cap
        let mut agg = LatencyTelemetryAggregator {
            retain_cap_override: Some(3),
            ..Default::default()
        };

        // Drop 4 recovery blocks (100..=103) -> 100 evicted from retained sets, 101..=103 retained
        for blk in 100_u64..=103 {
            agg.record(PipelineTelemetryEvent::RecoveryBacklogUpdated {
                enqueued_block: None,
                dropped_block: Some(blk),
                queued: 256,
                in_flight: 1,
                backlog_total: 257,
            });
        }
        assert_eq!(
            agg.recovery_queue_dropped_blocks,
            BTreeSet::from([101, 102, 103])
        );
        assert_eq!(
            agg.permanently_unrecovered_blocks,
            BTreeSet::from([101, 102, 103])
        );

        // Block 102 recovers via RecoveryOutcome, block 103 exact-scanned via BlockScanned
        agg.record(PipelineTelemetryEvent::RecoveryOutcome {
            block_number: 102,
            succeeded: true,
            failure_kind: None,
            error_summary: None,
        });
        agg.record(PipelineTelemetryEvent::BlockScanned {
            block_number: 103,
            pairs: 4,
            is_recovery: false,
            scan_mode: ScanMode::ExactBlock,
            ws_rx_to_consume_us: Some(100),
            consume_to_scan_start_us: 10,
            rpc_quote_us: 1000,
            rate_limit_sleep_us: 120,
            semaphore_wait_us: 5,
            leg1_batch_wall_us: 500,
            leg2_batch_wall_us: 500,
            total_scan_wall_us: 1100,
            rpc_request_count: 2,
            rpc_request_start_interval_us: vec![],
            route_compute_us: 100,
            prefilter_us: 1,
            leg1_calls_total: 10,
            leg1_calls_ok: 10,
            leg2_calls_raw: 10,
            leg2_calls_total: 10,
            leg2_calls_ok: 10,
            usable_routes: 10,
            raw_candidates: 0,
            prefiltered_candidates: 0,
            best_spread_bps: -1.0,
        });

        // Only block 101 remains unrecovered; no double counting
        assert_eq!(agg.recovery_queue_dropped_blocks, BTreeSet::from([101]));
        assert_eq!(agg.permanently_unrecovered_blocks, BTreeSet::from([101]));
        assert_eq!(agg.unique_exact_blocks_ok_total, 1);
    }

    #[tokio::test]
    async fn test_telemetry_shutdown_drains_queue_and_flushes_durable_ledger() {
        let dir = std::env::temp_dir();
        let db = dir.join("cryp_qa_telem_drain_test.db");
        let _ = std::fs::remove_file(&db);

        let durable = DurableRecoveryLedger::new(db.to_str().unwrap()).unwrap();
        let sess = durable.start_session("test_drain").unwrap();
        let (tx, mut rx) = mpsc::channel::<PipelineTelemetryEvent>(16);

        let handle = tokio::spawn(async move {
            let mut count = 0_u64;
            let mut agg = LatencyTelemetryAggregator::default();
            let mut write_errors = 0_u64;
            while let Some(ev) = rx.recv().await {
                persist_telemetry_event_durably(
                    &durable,
                    BASE_MAINNET_CHAIN_ID,
                    sess.session_id,
                    &ev,
                    &mut write_errors,
                );
                agg.record(ev);
                count += 1;
            }
            durable.finish_session_clean(sess.session_id).unwrap();
            let rec = durable
                .reconcile_in_memory(
                    BASE_MAINNET_CHAIN_ID,
                    sess.session_id,
                    Some(agg.unique_exact_blocks_ok_total),
                    Some(agg.unique_recovery_enqueued_total),
                    Some(agg.unique_recovery_completed_total),
                    Some(agg.unique_recovery_failed_total),
                )
                .unwrap();
            (
                count,
                write_errors,
                durable.summary().unwrap(),
                durable.event_count().unwrap(),
                rec,
            )
        });

        for blk in 1000..1005 {
            tx.try_send(PipelineTelemetryEvent::BlockScanned {
                block_number: blk,
                pairs: 4,
                is_recovery: false,
                scan_mode: ScanMode::ExactBlock,
                ws_rx_to_consume_us: Some(50),
                consume_to_scan_start_us: 10,
                rpc_quote_us: 500,
                rate_limit_sleep_us: 0,
                semaphore_wait_us: 0,
                leg1_batch_wall_us: 200,
                leg2_batch_wall_us: 200,
                total_scan_wall_us: 500,
                rpc_request_count: 2,
                rpc_request_start_interval_us: vec![],
                route_compute_us: 50,
                prefilter_us: 1,
                leg1_calls_total: 10,
                leg1_calls_ok: 10,
                leg2_calls_raw: 10,
                leg2_calls_total: 10,
                leg2_calls_ok: 10,
                usable_routes: 10,
                raw_candidates: 0,
                prefiltered_candidates: 0,
                best_spread_bps: -1.0,
            })
            .unwrap();
        }
        // Duplicate emission for block 1000 in the same session must be deduplicated in recovery_events
        tx.try_send(PipelineTelemetryEvent::BlockScanned {
            block_number: 1000,
            pairs: 4,
            is_recovery: false,
            scan_mode: ScanMode::ExactBlock,
            ws_rx_to_consume_us: Some(50),
            consume_to_scan_start_us: 10,
            rpc_quote_us: 500,
            rate_limit_sleep_us: 0,
            semaphore_wait_us: 0,
            leg1_batch_wall_us: 200,
            leg2_batch_wall_us: 200,
            total_scan_wall_us: 500,
            rpc_request_count: 2,
            rpc_request_start_interval_us: vec![],
            route_compute_us: 50,
            prefilter_us: 1,
            leg1_calls_total: 10,
            leg1_calls_ok: 10,
            leg2_calls_raw: 10,
            leg2_calls_total: 10,
            leg2_calls_ok: 10,
            usable_routes: 10,
            raw_candidates: 0,
            prefiltered_candidates: 0,
            best_spread_bps: -1.0,
        })
        .unwrap();

        // Drop sender to signal shutdown; receiver must drain all 6 buffered events
        drop(tx);
        let (drained, write_errors, summary, evt_count, rec) = handle.await.unwrap();
        assert_eq!(drained, 6);
        assert_eq!(write_errors, 0);
        assert_eq!(evt_count, 5); // duplicate block 1000 event deduplicated!
        assert_eq!(summary.observed_blocks, 5);
        assert_eq!(summary.realtime_scanned_blocks, 5);
        assert_eq!(summary.exact_scan_events, 5);
        assert!(rec.in_sync);

        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn test_reconciliation_after_retention_eviction() {
        let dir = std::env::temp_dir();
        let db = dir.join("cryp_qa_reconcile_eviction_test.db");
        let _ = std::fs::remove_file(&db);

        let durable = DurableRecoveryLedger::new(db.to_str().unwrap()).unwrap();
        let sess = durable.start_session("test_evict").unwrap();

        let mut agg = LatencyTelemetryAggregator::default();
        agg.retain_cap_override = Some(3); // Small cap forces eviction after 3 blocks
        let mut write_errors = 0_u64;

        // Process 10 unique blocks through production durable path + aggregator
        for blk in 100..110 {
            let ev_scan = PipelineTelemetryEvent::BlockScanned {
                block_number: blk,
                pairs: 4,
                is_recovery: false,
                scan_mode: ScanMode::ExactBlock,
                ws_rx_to_consume_us: Some(10),
                consume_to_scan_start_us: 1,
                rpc_quote_us: 100,
                rate_limit_sleep_us: 0,
                semaphore_wait_us: 0,
                leg1_batch_wall_us: 50,
                leg2_batch_wall_us: 50,
                total_scan_wall_us: 100,
                rpc_request_count: 1,
                rpc_request_start_interval_us: vec![],
                route_compute_us: 10,
                prefilter_us: 0,
                leg1_calls_total: 1,
                leg1_calls_ok: 1,
                leg2_calls_raw: 1,
                leg2_calls_total: 1,
                leg2_calls_ok: 1,
                usable_routes: 1,
                raw_candidates: 0,
                prefiltered_candidates: 0,
                best_spread_bps: -1.0,
            };
            persist_telemetry_event_durably(
                &durable,
                BASE_MAINNET_CHAIN_ID,
                sess.session_id,
                &ev_scan,
                &mut write_errors,
            );
            agg.record(ev_scan);

            let ev_enq = PipelineTelemetryEvent::RecoveryBacklogUpdated {
                enqueued_block: Some(blk + 1000),
                dropped_block: None,
                queued: 1,
                in_flight: 0,
                backlog_total: 1,
            };
            persist_telemetry_event_durably(
                &durable,
                BASE_MAINNET_CHAIN_ID,
                sess.session_id,
                &ev_enq,
                &mut write_errors,
            );
            agg.record(ev_enq);
        }

        // Verify in-memory sets WERE capped at 3 (7 older entries evicted),
        // while lifetime session totals are 10 and still reconcile cleanly!
        assert_eq!(agg.unique_exact_blocks_ok.len(), 3);
        assert_eq!(agg.recovery_enqueued_blocks.len(), 3);
        assert_eq!(agg.unique_exact_blocks_ok_total, 10);
        assert_eq!(agg.unique_recovery_enqueued_total, 10);
        assert_eq!(write_errors, 0);

        // Re-submit evicted block 100 with SAME context (realtime_scan) AND DIFFERENT context (recovery_scan):
        // bounded set was evicted, but authoritative lifetime unique counter MUST remain 10!
        for is_rec in [false, true] {
            let re_ev = PipelineTelemetryEvent::BlockScanned {
                block_number: 100,
                pairs: 4,
                is_recovery: is_rec,
                scan_mode: ScanMode::ExactBlock,
                ws_rx_to_consume_us: Some(10),
                consume_to_scan_start_us: 1,
                rpc_quote_us: 100,
                rate_limit_sleep_us: 0,
                semaphore_wait_us: 0,
                leg1_batch_wall_us: 50,
                leg2_batch_wall_us: 50,
                total_scan_wall_us: 100,
                rpc_request_count: 1,
                rpc_request_start_interval_us: vec![],
                route_compute_us: 10,
                prefilter_us: 0,
                leg1_calls_total: 1,
                leg1_calls_ok: 1,
                leg2_calls_raw: 1,
                leg2_calls_total: 1,
                leg2_calls_ok: 1,
                usable_routes: 1,
                raw_candidates: 0,
                prefiltered_candidates: 0,
                best_spread_bps: -1.0,
            };
            persist_telemetry_event_durably(
                &durable,
                BASE_MAINNET_CHAIN_ID,
                sess.session_id,
                &re_ev,
                &mut write_errors,
            );
            agg.record(re_ev);
        }

        let (mem_exact, mem_enq, mem_rec, mem_fail) =
            agg.session_unique_counts(BASE_MAINNET_CHAIN_ID);
        assert_eq!(mem_exact, 10);
        assert_eq!(agg.unique_exact_blocks_ok_total, 10);
        assert_eq!(mem_enq, 10);
        assert_eq!(write_errors, 0);

        let rec = durable
            .reconcile_in_memory(
                BASE_MAINNET_CHAIN_ID,
                sess.session_id,
                Some(mem_exact),
                Some(mem_enq),
                Some(mem_rec),
                Some(mem_fail),
            )
            .unwrap();
        assert!(
            rec.in_sync,
            "Expected in_sync after eviction + reappearance, got: {:?}",
            rec.discrepancies
        );

        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn test_failed_block_semantics_and_multichain_aggregator_isolation() {
        let dir = std::env::temp_dir();
        let db = dir.join("cryp_qa_failed_semantics_multichain_test.db");
        let _ = std::fs::remove_file(&db);

        let durable = DurableRecoveryLedger::new(db.to_str().unwrap()).unwrap();
        let sess = durable.start_session("test_failed_sem").unwrap();
        let mut agg = LatencyTelemetryAggregator::default();
        let mut write_errors = 0_u64;

        let mut emit = |chain_id: u64, ev: PipelineTelemetryEvent| {
            persist_telemetry_event_durably(
                &durable,
                chain_id,
                sess.session_id,
                &ev,
                &mut write_errors,
            );
            agg.record_for_chain(chain_id, ev);
        };

        // 1. Failure followed by recovery success (block 100 on Base)
        emit(
            8453,
            PipelineTelemetryEvent::RecoveryOutcome {
                block_number: 100,
                succeeded: false,
                failure_kind: None,
                error_summary: None,
            },
        );
        emit(
            8453,
            PipelineTelemetryEvent::RecoveryOutcome {
                block_number: 100,
                succeeded: true,
                failure_kind: None,
                error_summary: None,
            },
        );
        // 2. Failure followed by realtime exact scan (block 101 on Base)
        emit(
            8453,
            PipelineTelemetryEvent::RecoveryOutcome {
                block_number: 101,
                succeeded: false,
                failure_kind: None,
                error_summary: None,
            },
        );
        emit(
            8453,
            PipelineTelemetryEvent::BlockScanned {
                block_number: 101,
                pairs: 1,
                is_recovery: false,
                scan_mode: ScanMode::ExactBlock,
                ws_rx_to_consume_us: None,
                consume_to_scan_start_us: 0,
                rpc_quote_us: 0,
                rate_limit_sleep_us: 0,
                semaphore_wait_us: 0,
                leg1_batch_wall_us: 0,
                leg2_batch_wall_us: 0,
                total_scan_wall_us: 0,
                rpc_request_count: 1,
                rpc_request_start_interval_us: vec![],
                route_compute_us: 0,
                prefilter_us: 0,
                leg1_calls_total: 0,
                leg1_calls_ok: 0,
                leg2_calls_raw: 0,
                leg2_calls_total: 0,
                leg2_calls_ok: 0,
                usable_routes: 0,
                raw_candidates: 0,
                prefiltered_candidates: 0,
                best_spread_bps: 0.0,
            },
        );
        // 3. Failure followed by another failure + different context RECOVERY_FAILED (block 101 on Base)
        emit(
            8453,
            PipelineTelemetryEvent::RecoveryOutcome {
                block_number: 101,
                succeeded: false,
                failure_kind: None,
                error_summary: None,
            },
        );
        emit(
            8453,
            PipelineTelemetryEvent::BlockDeliveryIssue {
                kind: "RECOVERY_FAILED",
                block_number: 101,
                expected_block: 0,
                first_missing_block: 0,
                missing_count: 0,
                unrecovered_count: 0,
            },
        );
        // 4. Failure AFTER prior successful recovery (block 100 on Base -> still counts once!)
        emit(
            8453,
            PipelineTelemetryEvent::RecoveryOutcome {
                block_number: 100,
                succeeded: false,
                failure_kind: None,
                error_summary: None,
            },
        );
        // 5. Same block height 100 on Arbitrum (42161) -> independent chain counters
        emit(
            42161,
            PipelineTelemetryEvent::RecoveryOutcome {
                block_number: 100,
                succeeded: true,
                failure_kind: None,
                error_summary: None,
            },
        );

        assert_eq!(write_errors, 0);
        let (b_ex, b_enq, b_rec, b_fail) = agg.session_unique_counts(8453);
        assert_eq!((b_ex, b_enq, b_rec, b_fail), (1, 0, 1, 2)); // blocks 100 & 101 failed once each
        let (a_ex, a_enq, a_rec, a_fail) = agg.session_unique_counts(42161);
        assert_eq!((a_ex, a_enq, a_rec, a_fail), (0, 0, 1, 0));

        let rec_base = durable
            .reconcile_in_memory(
                8453,
                sess.session_id,
                Some(b_ex),
                Some(b_enq),
                Some(b_rec),
                Some(b_fail),
            )
            .unwrap();
        assert!(
            rec_base.in_sync,
            "Base reconciliation failed: {:?}",
            rec_base.discrepancies
        );

        let rec_arb = durable
            .reconcile_in_memory(
                42161,
                sess.session_id,
                Some(a_ex),
                Some(a_enq),
                Some(a_rec),
                Some(a_fail),
            )
            .unwrap();
        assert!(
            rec_arb.in_sync,
            "Arbitrum reconciliation failed: {:?}",
            rec_arb.discrepancies
        );

        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn test_production_completeness_range_gaps_delayed_and_checkpoint_persistence() {
        let dir = std::env::temp_dir();
        let db = dir.join("cryp_qa_prod_completeness_test.db");
        let _ = std::fs::remove_file(&db);

        let store = DataCompletenessStore::new(db.to_str().unwrap()).unwrap();
        let mut agg = LatencyTelemetryAggregator::default();

        // Leading gap 100..=102, observed 103..=107 (with 105 delayed via recovery), trailing gap up to 110
        agg.record(PipelineTelemetryEvent::BlockDeliveryIssue {
            kind: "BLOCK_GAP",
            block_number: 103,
            expected_block: 100,
            first_missing_block: 100,
            missing_count: 3,
            unrecovered_count: 3,
        });
        for blk in 103..=107 {
            agg.record(PipelineTelemetryEvent::BlockScanned {
                block_number: blk,
                pairs: 1,
                is_recovery: blk == 105,
                scan_mode: ScanMode::ExactBlock,
                ws_rx_to_consume_us: None,
                consume_to_scan_start_us: 0,
                rpc_quote_us: 0,
                rate_limit_sleep_us: 0,
                semaphore_wait_us: 0,
                leg1_batch_wall_us: 0,
                leg2_batch_wall_us: 0,
                total_scan_wall_us: 0,
                rpc_request_count: 1,
                rpc_request_start_interval_us: vec![],
                route_compute_us: 0,
                prefilter_us: 0,
                leg1_calls_total: 0,
                leg1_calls_ok: 0,
                leg2_calls_raw: 0,
                leg2_calls_total: 0,
                leg2_calls_ok: 0,
                usable_routes: 0,
                raw_candidates: 0,
                prefiltered_candidates: 0,
                best_spread_bps: 0.0,
            });
        }
        agg.record(PipelineTelemetryEvent::RpcBatchResult {
            rpc_errors: 2,
            rate_limit_429s: 1,
            retries: 1,
            failure_kinds: vec![
                DataFailureKind::RateLimited,
                DataFailureKind::TransportError,
            ],
            sample_error: None,
        });

        let report = build_and_persist_session_completeness_report(
            &store,
            BASE_MAINNET_CHAIN_ID,
            "shadow_realtime_monitor",
            &agg,
            110, // trailing latest block -> 108..=110 missed
        )
        .unwrap()
        .unwrap();

        assert_eq!(report.coverage.from_block, 100);
        assert_eq!(report.coverage.to_block, 110);
        assert_eq!(report.coverage.expected_blocks, 11);
        assert_eq!(report.coverage.observed_blocks, 5);
        assert_eq!(report.coverage.missing_blocks, 6); // 3 leading + 3 trailing
        assert_eq!(report.coverage.delayed_blocks, 1); // block 105
        assert_eq!(report.coverage.unrecovered_blocks, 3); // 100..=102
        assert_eq!(report.failures.rate_limited, 1);
        assert_eq!(report.failures.transport_errors, 1);
        assert_eq!(
            report.completeness_status,
            shared::completeness::CompletenessStatus::Partial
        );
        assert_eq!(store.report_count().unwrap(), 1);
        // Contiguous checkpoint cannot skip leading gap 100..=102 -> resume starts at 100
        assert_eq!(
            store
                .next_resume_block(BASE_MAINNET_CHAIN_ID, "shadow_realtime_monitor", 100, 110)
                .unwrap(),
            Some(100)
        );

        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn test_production_evidence_based_failure_classification_and_unknown_fallback() {
        let mut agg = LatencyTelemetryAggregator::default();

        // Actual typed failures from RPC batch and block scans
        agg.record(PipelineTelemetryEvent::RpcBatchResult {
            rpc_errors: 5,
            rate_limit_429s: 1,
            retries: 2,
            failure_kinds: vec![
                DataFailureKind::ArchiveUnavailable,
                DataFailureKind::StatePruned,
                DataFailureKind::RateLimited,
                DataFailureKind::TransportError,
                DataFailureKind::ProviderUnsupported,
            ],
            sample_error: Some("archive missing trie node".to_string()),
        });
        // Legacy/empty failure_kinds with non-429 errors MUST remain UnknownRpcError (not TransportError!)
        agg.record(PipelineTelemetryEvent::RpcBatchResult {
            rpc_errors: 2,
            rate_limit_429s: 0,
            retries: 0,
            failure_kinds: vec![],
            sample_error: None,
        });
        // Duplicate retries on block 500 must NOT inflate unique failed block count
        for _ in 0..3 {
            agg.record(PipelineTelemetryEvent::BlockScanFailed {
                block_number: 500,
                is_recovery: false,
                failure_kind: DataFailureKind::UnknownRpcError,
                error_summary: Some("opaque failure".to_string()),
            });
        }

        assert_eq!(agg.session_failures.archive_unavailable, 1);
        assert_eq!(agg.session_failures.state_pruned, 1);
        assert_eq!(agg.session_failures.rate_limited, 1);
        assert_eq!(agg.session_failures.transport_errors, 1);
        assert_eq!(agg.session_failures.provider_unsupported, 1);
        assert_eq!(agg.session_failures.unknown_errors, 5); // 2 from empty RpcBatchResult + 3 attempts on block 500
        assert_eq!(agg.block_scan_failures, 3);
        let (_, _, _, unique_failed) = agg.session_unique_counts(BASE_MAINNET_CHAIN_ID);
        assert_eq!(unique_failed, 1); // block 500 counted once in unique failed blocks
    }

    #[test]
    fn test_production_restart_leading_trailing_gaps_and_delayed_recovery() {
        let mut p = std::env::temp_dir();
        p.push(format!("cryp_prod_restart_gaps_{}.db", std::process::id()));
        let db = p.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&db);

        let store = DataCompletenessStore::new(&db).unwrap();
        let mut agg = LatencyTelemetryAggregator::default();

        // Explicit requested range 100..=106:
        // - 100..=101 leading gap
        // - 102 failed initially then recovered (delayed, NOT unrecovered)
        // - 103 exact-scanned
        // - 104..=106 trailing gap
        agg.record(PipelineTelemetryEvent::RecoveryBacklogUpdated {
            enqueued_block: Some(102),
            dropped_block: None,
            queued: 1,
            in_flight: 0,
            backlog_total: 1,
        });
        agg.record(PipelineTelemetryEvent::RecoveryOutcome {
            block_number: 102,
            succeeded: true,
            failure_kind: None,
            error_summary: None,
        });
        agg.record(PipelineTelemetryEvent::BlockScanned {
            block_number: 102,
            pairs: 1,
            is_recovery: true,
            scan_mode: ScanMode::ExactBlock,
            ws_rx_to_consume_us: None,
            consume_to_scan_start_us: 0,
            rpc_quote_us: 0,
            rate_limit_sleep_us: 0,
            semaphore_wait_us: 0,
            leg1_batch_wall_us: 0,
            leg2_batch_wall_us: 0,
            total_scan_wall_us: 0,
            rpc_request_count: 1,
            rpc_request_start_interval_us: vec![],
            route_compute_us: 0,
            prefilter_us: 0,
            leg1_calls_total: 0,
            leg1_calls_ok: 0,
            leg2_calls_raw: 0,
            leg2_calls_total: 0,
            leg2_calls_ok: 0,
            usable_routes: 0,
            raw_candidates: 0,
            prefiltered_candidates: 0,
            best_spread_bps: 0.0,
        });
        agg.record(PipelineTelemetryEvent::BlockScanned {
            block_number: 103,
            pairs: 1,
            is_recovery: false,
            scan_mode: ScanMode::ExactBlock,
            ws_rx_to_consume_us: None,
            consume_to_scan_start_us: 0,
            rpc_quote_us: 0,
            rate_limit_sleep_us: 0,
            semaphore_wait_us: 0,
            leg1_batch_wall_us: 0,
            leg2_batch_wall_us: 0,
            total_scan_wall_us: 0,
            rpc_request_count: 1,
            rpc_request_start_interval_us: vec![],
            route_compute_us: 0,
            prefilter_us: 0,
            leg1_calls_total: 0,
            leg1_calls_ok: 0,
            leg2_calls_raw: 0,
            leg2_calls_total: 0,
            leg2_calls_ok: 0,
            usable_routes: 0,
            raw_candidates: 0,
            prefiltered_candidates: 0,
            best_spread_bps: 0.0,
        });

        let report = build_and_persist_session_completeness_report_with_range(
            &store,
            BASE_MAINNET_CHAIN_ID,
            "explicit_gap_test",
            &agg,
            106,
            Some((100, 106)),
        )
        .unwrap()
        .unwrap();

        assert_eq!(report.range_source, RangeSource::ExplicitlyRequested);
        assert_eq!(report.coverage.from_block, 100);
        assert_eq!(report.coverage.to_block, 106);
        assert_eq!(report.coverage.expected_blocks, 7);
        assert_eq!(report.coverage.observed_blocks, 2);
        assert_eq!(report.coverage.missing_blocks, 5); // 100..=101 + 104..=106
        assert_eq!(report.coverage.delayed_blocks, 1); // 102 recovered late
        assert_eq!(report.coverage.unrecovered_blocks, 0); // 102 is no longer unrecovered
        assert_eq!(
            store
                .next_resume_block(BASE_MAINNET_CHAIN_ID, "explicit_gap_test", 100, 106)
                .unwrap(),
            Some(100)
        );

        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn test_recovery_exhausted_retries_and_unique_failed_accounting() {
        let mut agg = LatencyTelemetryAggregator::default();

        // Block 900: 3 failed attempts (different categories) followed by recovery success ->
        // all 3 failure categories preserved in session_failures, 0 unique failed blocks, 0 unrecovered!
        for (attempt, kind) in [
            (1, DataFailureKind::RateLimited),
            (2, DataFailureKind::ArchiveUnavailable),
            (3, DataFailureKind::TransportError),
        ] {
            agg.record(PipelineTelemetryEvent::RecoveryRetryAttemptFailed {
                block_number: 900,
                attempt,
                failure_kind: kind,
                error_summary: "retry err".to_string(),
            });
        }
        agg.record(PipelineTelemetryEvent::RecoveryOutcome {
            block_number: 900,
            succeeded: true,
            failure_kind: None,
            error_summary: None,
        });

        // Block 901: 4 failed attempts (StatePruned) + exhausted RecoveryOutcome ->
        // 4 attempts counted in session_failures (no double-count of final attempt), 1 unique failed block!
        for attempt in 1..=4 {
            agg.record(PipelineTelemetryEvent::RecoveryRetryAttemptFailed {
                block_number: 901,
                attempt,
                failure_kind: DataFailureKind::StatePruned,
                error_summary: "pruned".to_string(),
            });
        }
        agg.record(PipelineTelemetryEvent::RecoveryOutcome {
            block_number: 901,
            succeeded: false,
            failure_kind: Some(DataFailureKind::StatePruned),
            error_summary: Some("pruned".to_string()),
        });

        assert_eq!(agg.recovery_retry_failures, 7);
        assert_eq!(agg.session_failures.rate_limited, 1);
        assert_eq!(agg.session_failures.archive_unavailable, 1);
        assert_eq!(agg.session_failures.transport_errors, 1);
        assert_eq!(agg.session_failures.state_pruned, 4);
        assert_eq!(agg.session_unrecovered_blocks, BTreeSet::from([901]));
        let (_, _, unique_rec, unique_fail) = agg.session_unique_counts(BASE_MAINNET_CHAIN_ID);
        assert_eq!(unique_rec, 1);
        assert_eq!(unique_fail, 1);
    }

    #[test]
    fn test_shutdown_persistence_errors_propagate_to_result() {
        let mut p = std::env::temp_dir();
        p.push(format!("cryp_shutdown_err_{}.db", std::process::id()));
        let db = p.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&db);

        // Case 1: CheckpointPersistenceWorker write error propagates out of run_shutdown_persistence_sequence
        {
            let store = DataCompletenessStore::new(&db).unwrap();
            let cp = CheckpointPersistenceWorker::spawn(&db, 4).unwrap();
            let cp_handle = cp.handle().unwrap();
            {
                let conn = rusqlite::Connection::open(&db).unwrap();
                conn.execute_batch("DROP TABLE checkpoint_completed_blocks;")
                    .unwrap();
            }
            cp_handle
                .enqueue_block_completed(BASE_MAINNET_CHAIN_ID, "shutdown_err", 100, 102, 100)
                .unwrap();
            drop(cp_handle);

            let agg = LatencyTelemetryAggregator::default();
            let err = run_shutdown_persistence_sequence(
                cp,
                &store,
                BASE_MAINNET_CHAIN_ID,
                "shutdown_err",
                &agg,
                102,
                Some((100, 102)),
            )
            .unwrap_err();
            assert!(err.to_string().contains("write error"));
        }

        let _ = std::fs::remove_file(&db);

        // Case 2: completeness_reports save_report error propagates out of run_shutdown_persistence_sequence
        {
            let store = DataCompletenessStore::new(&db).unwrap();
            let cp = CheckpointPersistenceWorker::spawn(&db, 4).unwrap();
            {
                let conn = rusqlite::Connection::open(&db).unwrap();
                conn.execute_batch("DROP TABLE completeness_reports;")
                    .unwrap();
            }
            let agg = LatencyTelemetryAggregator::default();
            let err = run_shutdown_persistence_sequence(
                cp,
                &store,
                BASE_MAINNET_CHAIN_ID,
                "report_err",
                &agg,
                102,
                Some((100, 102)),
            )
            .unwrap_err();
            assert!(err.to_string().contains("completeness_reports"));
        }

        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn test_clean_shutdown_drains_checkpoints_before_report() {
        let mut p = std::env::temp_dir();
        p.push(format!("cryp_clean_drain_{}.db", std::process::id()));
        let db = p.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&db);

        let store = DataCompletenessStore::new(&db).unwrap();
        let cp = CheckpointPersistenceWorker::spawn(&db, 8).unwrap();
        let cp_handle = cp.handle().unwrap();
        let mut agg = LatencyTelemetryAggregator::default();

        for blk in 200..=204 {
            cp_handle
                .enqueue_block_completed(BASE_MAINNET_CHAIN_ID, "clean_drain", 200, 204, blk)
                .unwrap();
            agg.record(PipelineTelemetryEvent::BlockScanned {
                block_number: blk,
                pairs: 1,
                is_recovery: false,
                scan_mode: ScanMode::ExactBlock,
                ws_rx_to_consume_us: None,
                consume_to_scan_start_us: 0,
                rpc_quote_us: 0,
                rate_limit_sleep_us: 0,
                semaphore_wait_us: 0,
                leg1_batch_wall_us: 0,
                leg2_batch_wall_us: 0,
                total_scan_wall_us: 0,
                rpc_request_count: 1,
                rpc_request_start_interval_us: vec![],
                route_compute_us: 0,
                prefilter_us: 0,
                leg1_calls_total: 0,
                leg1_calls_ok: 0,
                leg2_calls_raw: 0,
                leg2_calls_total: 0,
                leg2_calls_ok: 0,
                usable_routes: 0,
                raw_candidates: 0,
                prefiltered_candidates: 0,
                best_spread_bps: 0.0,
            });
        }
        drop(cp_handle);

        let report = run_shutdown_persistence_sequence(
            cp,
            &store,
            BASE_MAINNET_CHAIN_ID,
            "clean_drain",
            &agg,
            204,
            Some((200, 204)),
        )
        .unwrap()
        .unwrap();

        assert_eq!(
            report.completeness_status,
            shared::completeness::CompletenessStatus::Complete
        );
        assert_eq!(store.report_count().unwrap(), 1);
        assert_eq!(
            store
                .next_resume_block(BASE_MAINNET_CHAIN_ID, "clean_drain", 200, 204)
                .unwrap(),
            None
        );

        let _ = std::fs::remove_file(&db);
    }
}
