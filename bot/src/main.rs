mod config;
mod logger;
mod scanner;
mod tax;

use anyhow::Result;
use config::BotConfig;
use logger::TaxLogger;
use std::time::Duration;
use tokio::time::sleep;
use tracing::{error, info};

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
        contract = %cfg.contract_address,
        dry_run = cfg.dry_run,
        poll_ms = cfg.poll_interval_ms,
        "Starting Rust Flash Loan Arbitrage Bot"
    );

    let mut is_executing = false;
    loop {
        if !is_executing {
            is_executing = true;
            if let Err(e) = scanner::run_cycle(&cfg, &logger).await {
                error!("Scan cycle error: {e:#}");
            }
            is_executing = false;
        }
        sleep(Duration::from_millis(cfg.poll_interval_ms)).await;
    }
}
