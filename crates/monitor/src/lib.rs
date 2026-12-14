use alloy::primitives::U256;
use alloy::providers::{Provider, ProviderBuilder, WsConnect};
use alloy::sol;
use alloy::transports::Transport;
use anyhow::{Context, Result};
use shared::config::SystemConfig;
use shared::types::{ArbitrageSignal, WatchedPair};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::sleep;
use tracing::{error, info, warn};

sol! {
    #[sol(rpc)]
    interface IUniswapV2Router {
        function getAmountsOut(uint256 amountIn, address[] calldata path) external view returns (uint256[] memory amounts);
    }
}

pub async fn run_monitor(
    cfg: SystemConfig,
    watchlist: Vec<WatchedPair>,
    tx: mpsc::Sender<ArbitrageSignal>,
) -> Result<()> {
    if let Some(ws_url) = &cfg.ws_url {
        let mut consecutive_short_disconnects: u32 = 0;
        loop {
            let started = std::time::Instant::now();
            match run_ws_monitor(ws_url, &cfg, &watchlist, &tx).await {
                Ok(_) => {
                    warn!("Monitor WebSocket stream ended; reconnecting in {}ms", cfg.poll_interval_ms);
                }
                Err(e) => {
                    warn!("Monitor WebSocket disconnected ({e:#}); reconnecting in {}ms", cfg.poll_interval_ms);
                }
            }
            if started.elapsed() < Duration::from_secs(15) {
                consecutive_short_disconnects += 1;
            } else {
                consecutive_short_disconnects = 0;
            }
            if consecutive_short_disconnects >= 3 {
                warn!("WebSocket unstable on public RPC; falling back to HTTP polling ({})", cfg.rpc_url);
                break;
            }
            sleep(Duration::from_millis(cfg.poll_interval_ms)).await;
        }
    }

    let url = cfg.rpc_url.parse().context("Invalid RPC_URL")?;
    let provider = ProviderBuilder::new().on_http(url);
    info!(rpc = %cfg.rpc_url, pairs = watchlist.len(), "Monitor running in HTTP polling mode");
    let mut poll_count: u64 = 0;
    loop {
        poll_count += 1;
        let block_num = provider.get_block_number().await.unwrap_or_default();
        match scan_watchlist(&provider, block_num, &cfg, &watchlist, &tx).await {
            Ok(best_spread_bps) => {
                if poll_count == 1 || poll_count % 10 == 0 {
                    info!(
                        poll = poll_count,
                        block = block_num,
                        pairs = watchlist.len(),
                        best_spread_bps = format!("{best_spread_bps:.2}"),
                        "Monitor HTTP heartbeat"
                    );
                }
            }
            Err(e) => {
                error!("Monitor HTTP scan error: {e:#}");
            }
        }
        sleep(Duration::from_millis(cfg.poll_interval_ms)).await;
    }
}

async fn run_ws_monitor(
    ws_url: &str,
    cfg: &SystemConfig,
    watchlist: &[WatchedPair],
    tx: &mpsc::Sender<ArbitrageSignal>,
) -> Result<()> {
    let provider = ProviderBuilder::new()
        .on_ws(WsConnect::new(ws_url))
        .await
        .context("Failed to connect monitor WebSocket")?;

    let mut sub = provider
        .subscribe_blocks()
        .await
        .context("Failed to subscribe to newHeads")?;

    info!(ws = %ws_url, pairs = watchlist.len(), "Monitor subscribed to live L2 blocks");

    let mut blocks_seen: u64 = 0;
    while let Ok(header) = sub.recv().await {
        blocks_seen += 1;
        if blocks_seen == 1 || blocks_seen % 10 == 0 {
            info!(block = header.number, blocks_seen, "Monitor scanning live block");
        }
        if let Err(e) = scan_watchlist(&provider, header.number, cfg, watchlist, tx).await {
            error!(block = header.number, "Monitor block scan error: {e:#}");
        }
    }

    Ok(())
}

async fn scan_watchlist<T, P>(
    provider: &P,
    block_number: u64,
    cfg: &SystemConfig,
    watchlist: &[WatchedPair],
    tx: &mpsc::Sender<ArbitrageSignal>,
) -> Result<f64>
where
    T: Transport + Clone,
    P: Provider<T>,
{
    let mut best_spread_bps: f64 = f64::NEG_INFINITY;

    for pair in watchlist {
        for (first_router, second_router, dir_label) in [
            (pair.router_a, pair.router_b, "A->B"),
            (pair.router_b, pair.router_a, "B->A"),
        ] {
            let r1 = IUniswapV2Router::new(first_router, provider);
            let r2 = IUniswapV2Router::new(second_router, provider);

            for &loan_wei in &cfg.loan_sizes_wei {
                let loan_u256 = U256::from(loan_wei);
                let Ok(leg1) = r1
                    .getAmountsOut(loan_u256, vec![pair.base_token, pair.quote_token])
                    .call()
                    .await
                else {
                    continue;
                };
                let Some(&mid_out) = leg1.amounts.get(1) else {
                    continue;
                };

                let Ok(leg2) = r2
                    .getAmountsOut(mid_out, vec![pair.quote_token, pair.base_token])
                    .call()
                    .await
                else {
                    continue;
                };
                let Some(&final_out) = leg2.amounts.get(1) else {
                    continue;
                };

                let final_wei: u128 = final_out.try_into().unwrap_or(u128::MAX);
                let spread_bps = ((final_wei as f64 - loan_wei as f64) / loan_wei as f64) * 10_000.0;
                if spread_bps > best_spread_bps {
                    best_spread_bps = spread_bps;
                }

                if final_wei > loan_wei {
                    let signal = ArbitrageSignal {
                        block_number,
                        pair: pair.clone(),
                        first_router,
                        second_router,
                        direction_label: dir_label,
                        candidate_loan_wei: loan_wei,
                        expected_final_wei: final_wei,
                    };
                    if tx.send(signal).await.is_err() {
                        return Ok(best_spread_bps);
                    }
                }
            }
        }
    }
    Ok(if best_spread_bps.is_finite() { best_spread_bps } else { 0.0 })
}
