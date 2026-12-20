use anyhow::Result;
use shared::config::SystemConfig;
use shared::ledger::VirtualLedger;
use shared::types::{
    ArbitrageSignal, PipelineTelemetryEvent, ScanMode, SimulatedTrade, TelemetryCounters,
};
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::{error, info, warn};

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
    blocks_scanned_realtime: u64,
    blocks_scanned_recovery: u64,
    exact_block_scans_ok: u64,
    latest_state_scans_ok: u64,
    unique_exact_blocks_ok: HashSet<u64>,
    block_scan_failures: u64,
    headers_coalesced_skipped: u64,
    ws_rx_to_consume_us: Vec<u64>,
    consume_to_scan_start_us: Vec<u64>,
    rpc_quote_us: Vec<u64>,
    rate_limit_sleep_us: Vec<u64>,
    route_compute_us: Vec<u64>,
    prefilter_us: Vec<u64>,
    signal_queue_wait_us: Vec<u64>,
    sim_us: Vec<u64>,
    total_header_to_sim_us: Vec<u64>,
    raw_candidates: u64,
    filtered_out: u64,
    stale_signals: u64,
    simulated_total: u64,
    simulated_approved: u64,
    sim_failures: u64,
    sim_failure_reasons: BTreeMap<&'static str, u64>,
    block_gaps: u64,
    unrecovered_blocks: u64,
    duplicate_headers: u64,
    out_of_order_headers: u64,
    overflow_dropped_headers: u64,
    signal_backpressure_events: u64,
    max_signal_queue_depth: usize,
}

impl LatencyTelemetryAggregator {
    fn record(&mut self, ev: PipelineTelemetryEvent) -> bool {
        match ev {
            PipelineTelemetryEvent::BlockScanned {
                block_number,
                is_recovery,
                scan_mode,
                ws_rx_to_consume_us,
                consume_to_scan_start_us,
                rpc_quote_us,
                rate_limit_sleep_us,
                route_compute_us,
                prefilter_us,
                raw_candidates,
                ..
            } => {
                if is_recovery {
                    self.blocks_scanned_recovery += 1;
                } else {
                    self.blocks_scanned_realtime += 1;
                }
                match scan_mode {
                    ScanMode::ExactBlock => {
                        self.exact_block_scans_ok += 1;
                        self.unique_exact_blocks_ok.insert(block_number);
                    }
                    ScanMode::LatestState => {
                        self.latest_state_scans_ok += 1;
                    }
                }
                self.raw_candidates += raw_candidates as u64;
                if let Some(ws_us) = ws_rx_to_consume_us {
                    Self::push_capped(&mut self.ws_rx_to_consume_us, ws_us);
                }
                Self::push_capped(&mut self.consume_to_scan_start_us, consume_to_scan_start_us);
                Self::push_capped(&mut self.rpc_quote_us, rpc_quote_us);
                Self::push_capped(&mut self.rate_limit_sleep_us, rate_limit_sleep_us);
                Self::push_capped(&mut self.route_compute_us, route_compute_us);
                Self::push_capped(&mut self.prefilter_us, prefilter_us);
                let total = self.blocks_scanned_realtime + self.blocks_scanned_recovery;
                total == 1 || total % 20 == 0
            }
            PipelineTelemetryEvent::HeadersCoalesced { skipped_count, .. } => {
                self.headers_coalesced_skipped += skipped_count;
                false
            }
            PipelineTelemetryEvent::BlockDeliveryIssue {
                kind,
                unrecovered_count,
                missing_count,
                ..
            } => {
                match kind {
                    "BLOCK_GAP" => {
                        self.block_gaps += 1;
                        self.unrecovered_blocks += unrecovered_count;
                    }
                    "DUPLICATE_HEADER" => self.duplicate_headers += 1,
                    "OUT_OF_ORDER_HEADER" => self.out_of_order_headers += 1,
                    "QUEUE_OVERFLOW_DROPPED" => {
                        self.overflow_dropped_headers += missing_count;
                        self.unrecovered_blocks += unrecovered_count;
                    }
                    "RECOVERY_FAILED" => self.unrecovered_blocks += unrecovered_count,
                    _ => {}
                }
                false
            }
            PipelineTelemetryEvent::SignalFilteredOut { prefilter_us, .. } => {
                self.filtered_out += 1;
                Self::push_capped(&mut self.prefilter_us, prefilter_us);
                false
            }
            PipelineTelemetryEvent::SignalQueued {
                queue_depth,
                backpressure,
                ..
            } => {
                if queue_depth > self.max_signal_queue_depth {
                    self.max_signal_queue_depth = queue_depth;
                }
                if backpressure {
                    self.signal_backpressure_events += 1;
                }
                false
            }
            PipelineTelemetryEvent::SignalStale { .. } => {
                self.stale_signals += 1;
                false
            }
            PipelineTelemetryEvent::SignalSimFailed { reason, .. } => {
                self.sim_failures += 1;
                *self.sim_failure_reasons.entry(reason).or_insert(0) += 1;
                false
            }
            PipelineTelemetryEvent::BlockScanFailed { .. } => {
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

    info!(
        rpc = %cfg.rpc_url,
        ws = ?cfg.ws_url,
        balancer_vault = %cfg.balancer_vault,
        min_net_inr = cfg.min_net_profit_inr,
        dry_run = cfg.dry_run,
        "Starting 4-Worker L2 Flash Loan Arbitrage Pipeline"
    );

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
    let (p_success_tx, p_success_rx) = tokio::sync::watch::channel(ledger.live_fill_rate(cfg.prior_win_rate));
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let (latest_block_tx, latest_block_rx) = tokio::sync::watch::channel(0_u64);

    // Background Telemetry Worker (non-blocking; never stalls detection or simulation)
    let telem_handle = tokio::spawn(async move {
        let mut agg = LatencyTelemetryAggregator::default();
        while let Some(ev) = telem_rx.recv().await {
            if agg.record(ev) {
                let total_skipped = agg.unrecovered_blocks + agg.headers_coalesced_skipped;
                info!(
                    ws_headers_rx = telem_counters.ws_headers_received.load(Ordering::Relaxed),
                    ws_headers_enqueued = telem_counters.ws_headers_enqueued.load(Ordering::Relaxed),
                    coalesced_skipped = agg.headers_coalesced_skipped,
                    realtime_blocks = agg.blocks_scanned_realtime,
                    recovered_blocks = agg.blocks_scanned_recovery,
                    exact_scans_ok = agg.exact_block_scans_ok,
                    latest_scans_ok = agg.latest_state_scans_ok,
                    unique_exact_blocks_ok = agg.unique_exact_blocks_ok.len(),
                    scan_failures = agg.block_scan_failures,
                    gaps = agg.block_gaps,
                    unrecovered_blocks = agg.unrecovered_blocks,
                    permanently_skipped = total_skipped,
                    dups = agg.duplicate_headers,
                    ooo = agg.out_of_order_headers,
                    hdr_dropped = agg.overflow_dropped_headers,
                    raw = agg.raw_candidates,
                    filtered_out = agg.filtered_out,
                    stale = agg.stale_signals,
                    sim_total = agg.simulated_total,
                    sim_ok = agg.simulated_approved,
                    sim_fail = agg.sim_failures,
                    sim_fail_reasons = ?agg.sim_failure_reasons,
                    sig_q_max = agg.max_signal_queue_depth,
                    sig_backpressure = agg.signal_backpressure_events,
                    telem_attempted = telem_counters.attempted.load(Ordering::Relaxed),
                    telem_delivered = telem_counters.delivered.load(Ordering::Relaxed),
                    telem_dropped = telem_counters.dropped.load(Ordering::Relaxed),
                    cpu_route = %LatencyTelemetryAggregator::fmt_stats(&agg.route_compute_us),
                    cpu_prefilter = %LatencyTelemetryAggregator::fmt_stats(&agg.prefilter_us),
                    rpc_quote = %LatencyTelemetryAggregator::fmt_stats(&agg.rpc_quote_us),
                    rate_sleep = %LatencyTelemetryAggregator::fmt_stats(&agg.rate_limit_sleep_us),
                    sig_q_wait = %LatencyTelemetryAggregator::fmt_stats(&agg.signal_queue_wait_us),
                    sim = %LatencyTelemetryAggregator::fmt_stats(&agg.sim_us),
                    total_ws = %LatencyTelemetryAggregator::fmt_stats(&agg.total_header_to_sim_us),
                    "Pipeline integrity & stage latency telemetry"
                );
            }
        }
    });

    // Worker 2: Monitor
    let mon_cfg = cfg.clone();
    let mon_telem = Some(telemetry.clone());
    let mon_handle = tokio::spawn(async move {
        if let Err(e) = monitor::run_monitor(mon_cfg, watchlist, sig_tx, shutdown_rx, latest_block_tx, mon_telem).await {
            error!("Monitor worker exited: {e:#}");
        }
    });

    // Worker 3: Simulator
    let sim_cfg = cfg.clone();
    let sim_blk_rx = latest_block_rx.clone();
    let sim_telem = Some(telemetry);
    let sim_handle = tokio::spawn(async move {
        if let Err(e) = simulator::run_simulator(sim_cfg, sig_rx, sim_tx, p_success_rx, sim_blk_rx, sim_telem).await {
            error!("Simulator worker exited: {e:#}");
        }
    });

    // Worker 4: Executor
    let exec_cfg = cfg.clone();
    let exec_handle = tokio::spawn(async move {
        if let Err(e) = executor::run_executor(exec_cfg, ledger, sim_rx, p_success_tx, shutdown_tx, latest_block_rx).await {
            error!("Executor worker exited: {e:#}");
        }
    });

    let _ = tokio::try_join!(mon_handle, sim_handle, exec_handle, telem_handle)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
            route_compute_us: 450,
            prefilter_us: 5,
            raw_candidates: 2,
            prefiltered_candidates: 1,
            best_spread_bps: -1.5,
        }));
        assert_eq!(agg.exact_block_scans_ok, 0);
        assert_eq!(agg.latest_state_scans_ok, 1);
        assert_eq!(agg.unique_exact_blocks_ok.len(), 0);
        assert_eq!(agg.ws_rx_to_consume_us.len(), 0);
        assert_eq!(LatencyTelemetryAggregator::percentiles_u64(&agg.ws_rx_to_consume_us), None);
        assert_eq!(LatencyTelemetryAggregator::percentiles_u64(&agg.route_compute_us).unwrap().p50, 450);

        agg.record(PipelineTelemetryEvent::BlockDeliveryIssue {
            kind: "QUEUE_OVERFLOW_DROPPED",
            block_number: 101,
            expected_block: 101,
            missing_count: 1,
            unrecovered_count: 1,
        });
        agg.record(PipelineTelemetryEvent::HeadersCoalesced {
            skipped_count: 3,
            latest_block_number: 105,
        });
        assert_eq!(agg.overflow_dropped_headers, 1);
        assert_eq!(agg.unrecovered_blocks, 1);
        assert_eq!(agg.headers_coalesced_skipped, 3);

        agg.record(PipelineTelemetryEvent::SignalStale {
            block_number: 100,
            latest_block: 104,
            reason: "STALE_BLOCK_AGE",
        });
        agg.record(PipelineTelemetryEvent::SignalQueued {
            queue_depth: 128,
            queue_capacity: 128,
            backpressure: true,
        });
        assert_eq!(agg.stale_signals, 1);
        assert_eq!(agg.signal_backpressure_events, 1);
        assert_eq!(agg.max_signal_queue_depth, 128);
    }
}
