mod config;
mod logger;
mod scanner;
mod tax;

use anyhow::Result;
use config::BotConfig;
use logger::TaxLogger;
use std::time::Duration;
use tokio::time::sleep;
use tracing::{error, info, warn};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cfg = BotConfig::from_env()?;
    let logger = TaxLogger::new(&cfg.tax_db_path, &cfg.tax_csv_path)?;

    info!(
        rpc = %cfg.rpc_url,
        ws = ?cfg.ws_url,
        contract = %cfg.contract_address,
        pairs = cfg.target_tokens.len(),
        dry_run = cfg.dry_run,
        "Starting Rust Flash Loan Arbitrage Bot"
    );

    if cfg.ws_url.is_some() {
        loop {
            if let Err(e) = scanner::run_ws_loop(&cfg, &logger).await {
                warn!("WebSocket loop disconnected ({e:#}); retrying in {}ms", cfg.poll_interval_ms);
                sleep(Duration::from_millis(cfg.poll_interval_ms)).await;
            }
        }
    } else {
        loop {
            if let Err(e) = scanner::run_http_cycle(&cfg, &logger).await {
                error!("HTTP scan cycle error: {e:#}");
            }
            sleep(Duration::from_millis(cfg.poll_interval_ms)).await;
        }
    }
}
