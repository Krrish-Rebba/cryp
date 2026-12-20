use anyhow::Result;
use shared::config::SystemConfig;
use shared::ledger::VirtualLedger;
use shared::types::{ArbitrageSignal, PipelineTelemetryEvent, SimulatedTrade};
use tokio::sync::mpsc;
use tracing::{error, info, warn};

#[derive(Default)]
struct LatencyTelemetryAggregator {
    blocks_scanned: u64,
    scan_us_samples: Vec<u64>,
    ingest_us_samples: Vec<u64>,
    sim_us_samples: Vec<u64>,
    e2e_us_samples: Vec<u64>,
    raw_candidates: u64,
    filtered_out: u64,
    simulated_total: u64,
    simulated_approved: u64,
}

impl LatencyTelemetryAggregator {
    fn record(&mut self, ev: PipelineTelemetryEvent) -> bool {
        match ev {
            PipelineTelemetryEvent::BlockScanned {
                scan_us,
                raw_candidates,
                ..
            } => {
                self.blocks_scanned += 1;
                self.raw_candidates += raw_candidates as u64;
                Self::push_capped(&mut self.scan_us_samples, scan_us);
                self.blocks_scanned == 1 || self.blocks_scanned % 20 == 0
            }
            PipelineTelemetryEvent::SignalFilteredOut { .. } => {
                self.filtered_out += 1;
                false
            }
            PipelineTelemetryEvent::SignalSimulated {
                approved,
                ingest_to_detect_us,
                sim_us,
                end_to_end_us,
                ..
            } => {
                self.simulated_total += 1;
                if approved {
                    self.simulated_approved += 1;
                }
                Self::push_capped(&mut self.ingest_us_samples, ingest_to_detect_us);
                Self::push_capped(&mut self.sim_us_samples, sim_us);
                Self::push_capped(&mut self.e2e_us_samples, end_to_end_us);
                false
            }
        }
    }

    fn push_capped(buf: &mut Vec<u64>, val: u64) {
        if buf.len() >= 200 {
            buf.remove(0);
        }
        buf.push(val);
    }

    fn p50_p90_max(samples: &[u64]) -> (u64, u64, u64) {
        if samples.is_empty() {
            return (0, 0, 0);
        }
        let mut s = samples.to_vec();
        s.sort_unstable();
        (s[s.len() / 2], s[(s.len() * 9) / 10], s[s.len() - 1])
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
    let (p_success_tx, p_success_rx) = tokio::sync::watch::channel(ledger.live_fill_rate(cfg.prior_win_rate));
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let (latest_block_tx, latest_block_rx) = tokio::sync::watch::channel(0_u64);

    // Background Telemetry Worker (non-blocking; never stalls detection or simulation)
    let telem_handle = tokio::spawn(async move {
        let mut agg = LatencyTelemetryAggregator::default();
        while let Some(ev) = telem_rx.recv().await {
            if agg.record(ev) {
                let (scan_p50, scan_p90, scan_max) =
                    LatencyTelemetryAggregator::p50_p90_max(&agg.scan_us_samples);
                let (sim_p50, sim_p90, sim_max) =
                    LatencyTelemetryAggregator::p50_p90_max(&agg.sim_us_samples);
                let (e2e_p50, e2e_p90, e2e_max) =
                    LatencyTelemetryAggregator::p50_p90_max(&agg.e2e_us_samples);
                info!(
                    blocks = agg.blocks_scanned,
                    raw = agg.raw_candidates,
                    prefiltered_out = agg.filtered_out,
                    sim_total = agg.simulated_total,
                    sim_ok = agg.simulated_approved,
                    scan_ms = format!("{:.1}/{:.1}/{:.1}", scan_p50 as f64 / 1000.0, scan_p90 as f64 / 1000.0, scan_max as f64 / 1000.0),
                    sim_ms = format!("{:.1}/{:.1}/{:.1}", sim_p50 as f64 / 1000.0, sim_p90 as f64 / 1000.0, sim_max as f64 / 1000.0),
                    e2e_ms = format!("{:.1}/{:.1}/{:.1}", e2e_p50 as f64 / 1000.0, e2e_p90 as f64 / 1000.0, e2e_max as f64 / 1000.0),
                    "Pipeline latency telemetry (p50/p90/max)"
                );
            }
        }
    });

    // Worker 2: Monitor
    let mon_cfg = cfg.clone();
    let mon_telem = Some(telem_tx.clone());
    let mon_handle = tokio::spawn(async move {
        if let Err(e) = monitor::run_monitor(mon_cfg, watchlist, sig_tx, shutdown_rx, latest_block_tx, mon_telem).await {
            error!("Monitor worker exited: {e:#}");
        }
    });

    // Worker 3: Simulator
    let sim_cfg = cfg.clone();
    let sim_blk_rx = latest_block_rx.clone();
    let sim_telem = Some(telem_tx);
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
    fn test_latency_telemetry_aggregator_tracks_stages_and_percentiles() {
        let mut agg = LatencyTelemetryAggregator::default();
        assert!(agg.record(PipelineTelemetryEvent::BlockScanned {
            block_number: 100,
            pairs: 4,
            scan_us: 12_000,
            raw_candidates: 2,
            prefiltered_candidates: 1,
            best_spread_bps: -1.5,
        }));
        assert!(!agg.record(PipelineTelemetryEvent::SignalFilteredOut {
            block_number: 100,
            symbol: "CFG_0".into(),
            gross_wei: 100,
            min_cost_floor_wei: 1000,
            prefilter_us: 1,
        }));
        assert!(!agg.record(PipelineTelemetryEvent::SignalSimulated {
            block_number: 100,
            symbol: "CFG_1".into(),
            approved: true,
            net_inr: 2.5,
            ev_inr: 1.2,
            ingest_to_detect_us: 500,
            sim_us: 8_000,
            end_to_end_us: 8_500,
        }));
        assert_eq!(agg.blocks_scanned, 1);
        assert_eq!(agg.raw_candidates, 2);
        assert_eq!(agg.filtered_out, 1);
        assert_eq!(agg.simulated_total, 1);
        assert_eq!(agg.simulated_approved, 1);
        assert_eq!(LatencyTelemetryAggregator::p50_p90_max(&agg.scan_us_samples), (12_000, 12_000, 12_000));
        assert_eq!(LatencyTelemetryAggregator::p50_p90_max(&agg.e2e_us_samples), (8_500, 8_500, 8_500));
    }
}
