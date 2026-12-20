use anyhow::Result;
use shared::config::SystemConfig;
use shared::ledger::VirtualLedger;
use shared::types::{ArbitrageSignal, SimulatedTrade};
use tokio::sync::mpsc;
use tracing::{error, info, warn};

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
    let (p_success_tx, p_success_rx) = tokio::sync::watch::channel(ledger.live_fill_rate(cfg.prior_win_rate));
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let (latest_block_tx, latest_block_rx) = tokio::sync::watch::channel(0_u64);

    // Worker 2: Monitor
    let mon_cfg = cfg.clone();
    let mon_handle = tokio::spawn(async move {
        if let Err(e) = monitor::run_monitor(mon_cfg, watchlist, sig_tx, shutdown_rx, latest_block_tx).await {
            error!("Monitor worker exited: {e:#}");
        }
    });

    // Worker 3: Simulator
    let sim_cfg = cfg.clone();
    let sim_blk_rx = latest_block_rx.clone();
    let sim_handle = tokio::spawn(async move {
        if let Err(e) = simulator::run_simulator(sim_cfg, sig_rx, sim_tx, p_success_rx, sim_blk_rx).await {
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

    let _ = tokio::try_join!(mon_handle, sim_handle, exec_handle)?;
    Ok(())
}
