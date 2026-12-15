use alloy::primitives::{aliases::U24, Address, U160, U256};
use alloy::providers::{Provider, ProviderBuilder, WsConnect};
use alloy::sol;
use alloy::transports::Transport;
use anyhow::{Context, Result};
use futures::future::join_all;
use shared::config::SystemConfig;
use shared::types::{ArbitrageSignal, WatchedPair};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, Semaphore};
use tokio::time::sleep;
use tracing::{error, info, warn};

sol! {
    #[sol(rpc)]
    interface IUniswapV2Router {
        function getAmountsOut(uint256 amountIn, address[] calldata path) external view returns (uint256[] memory amounts);
    }

    #[sol(rpc)]
    interface IQuoterV2 {
        struct QuoteExactInputSingleParams {
            address tokenIn;
            address tokenOut;
            uint256 amountIn;
            uint24 fee;
            uint160 sqrtPriceLimitX96;
        }

        function quoteExactInputSingle(QuoteExactInputSingleParams memory params)
            external
            returns (
                uint256 amountOut,
                uint160 sqrtPriceX96After,
                uint32 initializedTicksCrossed,
                uint256 gasEstimate
            );
    }

    #[sol(rpc)]
    interface IAeroRouter {
        struct Route {
            address from;
            address to;
            bool stable;
            address factory;
        }

        function getAmountsOut(uint256 amountIn, Route[] memory routes)
            external
            view
            returns (uint256[] memory amounts);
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
            if started.elapsed() < Duration::from_secs(60) {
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
            Ok((best_spread_bps, best_label)) => {
                if poll_count == 1 || poll_count % 5 == 0 {
                    info!(
                        poll = poll_count,
                        block = block_num,
                        pairs = watchlist.len(),
                        best_pair = %best_label,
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
) -> Result<(f64, String)>
where
    T: Transport + Clone,
    P: Provider<T>,
{
    let mut futs = Vec::new();
    let sem = Arc::new(Semaphore::new(8));
    let v3_quoter_addr = cfg
        .uniswap_v3_quoter
        .as_deref()
        .and_then(|s| Address::from_str(s).ok());
    let v3_router_addr = cfg
        .uniswap_v3_router
        .as_deref()
        .and_then(|s| Address::from_str(s).ok())
        .or(v3_quoter_addr);
    let aero_router_addr = cfg
        .aerodrome_router
        .as_deref()
        .and_then(|s| Address::from_str(s).ok());
    let aero_factory_addr = cfg
        .aerodrome_factory
        .as_deref()
        .and_then(|s| Address::from_str(s).ok());

    for pair in watchlist {
        // 1. V2 <-> V2 routes
        for (first_router, second_router, dir_label) in [
            (pair.router_a, pair.router_b, "A->B"),
            (pair.router_b, pair.router_a, "B->A"),
        ] {
            for &loan_wei in &cfg.loan_sizes_wei {
                let sem_ref = Arc::clone(&sem);
                futs.push(Box::pin(async move {
                    let _permit = sem_ref.acquire().await.ok()?;
                    let r1 = IUniswapV2Router::new(first_router, provider);
                    let r2 = IUniswapV2Router::new(second_router, provider);
                    let loan_u256 = U256::from(loan_wei);

                    let leg1 = r1
                        .getAmountsOut(loan_u256, vec![pair.base_token, pair.quote_token])
                        .call()
                        .await
                        .ok()?;
                    let &mid_out = leg1.amounts.get(1)?;

                    let leg2 = r2
                        .getAmountsOut(mid_out, vec![pair.quote_token, pair.base_token])
                        .call()
                        .await
                        .ok()?;
                    let &final_out = leg2.amounts.get(1)?;

                    let final_wei: u128 = final_out.try_into().unwrap_or(u128::MAX);
                    let spread_bps =
                        ((final_wei as f64 - loan_wei as f64) / loan_wei as f64) * 10_000.0;

                    Some((
                        spread_bps,
                        format!("{} {}", pair.symbol, dir_label),
                        ArbitrageSignal {
                            block_number,
                            pair: pair.clone(),
                            first_router,
                            second_router,
                            direction_label: dir_label,
                            candidate_loan_wei: loan_wei,
                            expected_final_wei: final_wei,
                        },
                    ))
                }) as std::pin::Pin<Box<dyn std::future::Future<Output = Option<(f64, String, ArbitrageSignal)>> + Send>>);
            }
        }

        // 2. Uniswap V3 (0.01% / 0.05% / 0.30%) <-> V2 cross-architecture routes
        if let (Some(quoter_addr), Some(v3_router)) = (v3_quoter_addr, v3_router_addr) {
            for (v2_router, v2_name) in [(pair.router_a, "V2A"), (pair.router_b, "V2B")] {
                for fee_bps_u32 in [100_u32, 500_u32, 3000_u32] {
                    for &loan_wei in &cfg.loan_sizes_wei {
                        // V3 -> V2
                        let sem_ref = Arc::clone(&sem);
                        futs.push(Box::pin(async move {
                            let _permit = sem_ref.acquire().await.ok()?;
                            let q = IQuoterV2::new(quoter_addr, provider);
                            let r2 = IUniswapV2Router::new(v2_router, provider);
                            let loan_u256 = U256::from(loan_wei);

                            let leg1 = q
                                .quoteExactInputSingle(IQuoterV2::QuoteExactInputSingleParams {
                                    tokenIn: pair.base_token,
                                    tokenOut: pair.quote_token,
                                    amountIn: loan_u256,
                                    fee: U24::from(fee_bps_u32),
                                    sqrtPriceLimitX96: U160::ZERO,
                                })
                                .call()
                                .await
                                .ok()?;

                            let leg2 = r2
                                .getAmountsOut(leg1.amountOut, vec![pair.quote_token, pair.base_token])
                                .call()
                                .await
                                .ok()?;
                            let &final_out = leg2.amounts.get(1)?;

                            let final_wei: u128 = final_out.try_into().unwrap_or(u128::MAX);
                            let spread_bps =
                                ((final_wei as f64 - loan_wei as f64) / loan_wei as f64) * 10_000.0;
                            let dir = if v2_name == "V2A" { "V3->V2A" } else { "V3->V2B" };

                            Some((
                                spread_bps,
                                format!("{} {}({})", pair.symbol, dir, fee_bps_u32),
                                ArbitrageSignal {
                                    block_number,
                                    pair: pair.clone(),
                                    first_router: v3_router,
                                    second_router: v2_router,
                                    direction_label: dir,
                                    candidate_loan_wei: loan_wei,
                                    expected_final_wei: final_wei,
                                },
                            ))
                        }));

                        // V2 -> V3
                        let sem_ref2 = Arc::clone(&sem);
                        futs.push(Box::pin(async move {
                            let _permit = sem_ref2.acquire().await.ok()?;
                            let r1 = IUniswapV2Router::new(v2_router, provider);
                            let q = IQuoterV2::new(quoter_addr, provider);
                            let loan_u256 = U256::from(loan_wei);

                            let leg1 = r1
                                .getAmountsOut(loan_u256, vec![pair.base_token, pair.quote_token])
                                .call()
                                .await
                                .ok()?;
                            let &mid_out = leg1.amounts.get(1)?;

                            let leg2 = q
                                .quoteExactInputSingle(IQuoterV2::QuoteExactInputSingleParams {
                                    tokenIn: pair.quote_token,
                                    tokenOut: pair.base_token,
                                    amountIn: mid_out,
                                    fee: U24::from(fee_bps_u32),
                                    sqrtPriceLimitX96: U160::ZERO,
                                })
                                .call()
                                .await
                                .ok()?;

                            let final_wei: u128 = leg2.amountOut.try_into().unwrap_or(u128::MAX);
                            let spread_bps =
                                ((final_wei as f64 - loan_wei as f64) / loan_wei as f64) * 10_000.0;
                            let dir = if v2_name == "V2A" { "V2A->V3" } else { "V2B->V3" };

                            Some((
                                spread_bps,
                                format!("{} {}({})", pair.symbol, dir, fee_bps_u32),
                                ArbitrageSignal {
                                    block_number,
                                    pair: pair.clone(),
                                    first_router: v2_router,
                                    second_router: v3_router,
                                    direction_label: dir,
                                    candidate_loan_wei: loan_wei,
                                    expected_final_wei: final_wei,
                                },
                            ))
                        }));
                    }
                }
            }
        }

        // 3. Aerodrome (Base #1 DEX) <-> Uniswap V3 (0.01% / 0.05% / 0.30%)
        if let (Some(aero_router), Some(aero_factory), Some(quoter_addr), Some(v3_router)) =
            (aero_router_addr, aero_factory_addr, v3_quoter_addr, v3_router_addr)
        {
            for fee_bps_u32 in [100_u32, 500_u32, 3000_u32] {
                for &loan_wei in &cfg.loan_sizes_wei {
                    // Aero -> V3
                    let sem_ref = Arc::clone(&sem);
                    futs.push(Box::pin(async move {
                        let _permit = sem_ref.acquire().await.ok()?;
                        let aero = IAeroRouter::new(aero_router, provider);
                        let q = IQuoterV2::new(quoter_addr, provider);
                        let loan_u256 = U256::from(loan_wei);

                        let leg1 = aero
                            .getAmountsOut(
                                loan_u256,
                                vec![IAeroRouter::Route {
                                    from: pair.base_token,
                                    to: pair.quote_token,
                                    stable: false,
                                    factory: aero_factory,
                                }],
                            )
                            .call()
                            .await
                            .ok()?;
                        let &mid_out = leg1.amounts.get(1)?;

                        let leg2 = q
                            .quoteExactInputSingle(IQuoterV2::QuoteExactInputSingleParams {
                                tokenIn: pair.quote_token,
                                tokenOut: pair.base_token,
                                amountIn: mid_out,
                                fee: U24::from(fee_bps_u32),
                                sqrtPriceLimitX96: U160::ZERO,
                            })
                            .call()
                            .await
                            .ok()?;

                        let final_wei: u128 = leg2.amountOut.try_into().unwrap_or(u128::MAX);
                        let spread_bps =
                            ((final_wei as f64 - loan_wei as f64) / loan_wei as f64) * 10_000.0;

                        Some((
                            spread_bps,
                            format!("{} Aero->V3({})", pair.symbol, fee_bps_u32),
                            ArbitrageSignal {
                                block_number,
                                pair: pair.clone(),
                                first_router: aero_router,
                                second_router: v3_router,
                                direction_label: "Aero->V3",
                                candidate_loan_wei: loan_wei,
                                expected_final_wei: final_wei,
                            },
                        ))
                    }));

                    // V3 -> Aero
                    let sem_ref2 = Arc::clone(&sem);
                    futs.push(Box::pin(async move {
                        let _permit = sem_ref2.acquire().await.ok()?;
                        let q = IQuoterV2::new(quoter_addr, provider);
                        let aero = IAeroRouter::new(aero_router, provider);
                        let loan_u256 = U256::from(loan_wei);

                        let leg1 = q
                            .quoteExactInputSingle(IQuoterV2::QuoteExactInputSingleParams {
                                tokenIn: pair.base_token,
                                tokenOut: pair.quote_token,
                                amountIn: loan_u256,
                                fee: U24::from(fee_bps_u32),
                                sqrtPriceLimitX96: U160::ZERO,
                            })
                            .call()
                            .await
                            .ok()?;

                        let leg2 = aero
                            .getAmountsOut(
                                leg1.amountOut,
                                vec![IAeroRouter::Route {
                                    from: pair.quote_token,
                                    to: pair.base_token,
                                    stable: false,
                                    factory: aero_factory,
                                }],
                            )
                            .call()
                            .await
                            .ok()?;
                        let &final_out = leg2.amounts.get(1)?;

                        let final_wei: u128 = final_out.try_into().unwrap_or(u128::MAX);
                        let spread_bps =
                            ((final_wei as f64 - loan_wei as f64) / loan_wei as f64) * 10_000.0;

                        Some((
                            spread_bps,
                            format!("{} V3({})->Aero", pair.symbol, fee_bps_u32),
                            ArbitrageSignal {
                                block_number,
                                pair: pair.clone(),
                                first_router: v3_router,
                                second_router: aero_router,
                                direction_label: "V3->Aero",
                                candidate_loan_wei: loan_wei,
                                expected_final_wei: final_wei,
                            },
                        ))
                    }));
                }
            }
        }
    }

    let results = join_all(futs).await;
    let mut best_spread_bps: f64 = f64::NEG_INFINITY;
    let mut best_label = String::from("none");

    for item in results.into_iter().flatten() {
        let (spread_bps, label, signal) = item;
        if spread_bps > best_spread_bps {
            best_spread_bps = spread_bps;
            best_label = label;
        }
        if signal.expected_final_wei > signal.candidate_loan_wei && tx.send(signal).await.is_err() {
            break;
        }
    }

    Ok((
        if best_spread_bps.is_finite() {
            best_spread_bps
        } else {
            0.0
        },
        best_label,
    ))
}
