use alloy::primitives::{
    aliases::{I24, U24},
    Address, Bytes, U160, U256,
};
use alloy::providers::{Provider, ProviderBuilder, WsConnect};
use alloy::sol;
use alloy::sol_types::SolCall;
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

const MULTICALL_CHUNK_SIZE: usize = 80;
const MAX_CONCURRENT_MULTICALLS: usize = 4;

sol! {
    #[sol(rpc)]
    interface IMulticall3 {
        struct Call3 {
            address target;
            bool allowFailure;
            bytes callData;
        }
        struct Result {
            bool success;
            bytes returnData;
        }
        function aggregate3(Call3[] calldata calls) external payable returns (Result[] memory returnData);
    }

    interface IUniswapV2Router {
        function getAmountsOut(uint256 amountIn, address[] calldata path) external view returns (uint256[] memory amounts);
    }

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
            returns (uint256 amountOut, uint160 sqrtPriceX96After, uint32 initializedTicksCrossed, uint256 gasEstimate);
    }

    interface IAeroRouter {
        struct Route {
            address from;
            address to;
            bool stable;
            address factory;
        }
        function getAmountsOut(uint256 amountIn, Route[] memory routes) external view returns (uint256[] memory amounts);
    }

    interface IAeroClQuoter {
        struct QuoteExactInputSingleParams {
            address tokenIn;
            address tokenOut;
            uint256 amountIn;
            int24 tickSpacing;
            uint160 sqrtPriceLimitX96;
        }
        function quoteExactInputSingle(QuoteExactInputSingleParams memory params)
            external
            returns (uint256 amountOut, uint160 sqrtPriceX96After, uint32 initializedTicksCrossed, uint256 gasEstimate);
    }
}

#[derive(Clone, Copy)]
enum LegQuoter {
    V2 { router: Address },
    V3 { quoter: Address, router: Address, fee: u32 },
    AeroV2 { router: Address, factory: Address },
    AeroCl { quoter: Address, router: Address, tick_spacing: i32 },
}

impl LegQuoter {
    fn exec_router(&self) -> Address {
        match *self {
            LegQuoter::V2 { router } => router,
            LegQuoter::V3 { router, .. } => router,
            LegQuoter::AeroV2 { router, .. } => router,
            LegQuoter::AeroCl { router, .. } => router,
        }
    }

    fn encode_quote(&self, token_in: Address, token_out: Address, amount_in: U256) -> (Address, Bytes) {
        match *self {
            LegQuoter::V2 { router } => {
                let data = IUniswapV2Router::getAmountsOutCall {
                    amountIn: amount_in,
                    path: vec![token_in, token_out],
                }
                .abi_encode();
                (router, Bytes::from(data))
            }
            LegQuoter::V3 { quoter, fee, .. } => {
                let data = IQuoterV2::quoteExactInputSingleCall {
                    params: IQuoterV2::QuoteExactInputSingleParams {
                        tokenIn: token_in,
                        tokenOut: token_out,
                        amountIn: amount_in,
                        fee: U24::from(fee),
                        sqrtPriceLimitX96: U160::ZERO,
                    },
                }
                .abi_encode();
                (quoter, Bytes::from(data))
            }
            LegQuoter::AeroV2 { router, factory } => {
                let data = IAeroRouter::getAmountsOutCall {
                    amountIn: amount_in,
                    routes: vec![IAeroRouter::Route {
                        from: token_in,
                        to: token_out,
                        stable: false,
                        factory,
                    }],
                }
                .abi_encode();
                (router, Bytes::from(data))
            }
            LegQuoter::AeroCl { quoter, tick_spacing, .. } => {
                let ts = I24::try_from(tick_spacing).unwrap_or_default();
                let data = IAeroClQuoter::quoteExactInputSingleCall {
                    params: IAeroClQuoter::QuoteExactInputSingleParams {
                        tokenIn: token_in,
                        tokenOut: token_out,
                        amountIn: amount_in,
                        tickSpacing: ts,
                        sqrtPriceLimitX96: U160::ZERO,
                    },
                }
                .abi_encode();
                (quoter, Bytes::from(data))
            }
        }
    }

    fn decode_amount_out(&self, data: &[u8]) -> Option<U256> {
        match *self {
            LegQuoter::V2 { .. } => IUniswapV2Router::getAmountsOutCall::abi_decode_returns(data, false)
                .ok()
                .and_then(|r| r.amounts.get(1).copied()),
            LegQuoter::V3 { .. } => IQuoterV2::quoteExactInputSingleCall::abi_decode_returns(data, false)
                .ok()
                .map(|r| r.amountOut),
            LegQuoter::AeroV2 { .. } => IAeroRouter::getAmountsOutCall::abi_decode_returns(data, false)
                .ok()
                .and_then(|r| r.amounts.get(1).copied()),
            LegQuoter::AeroCl { .. } => IAeroClQuoter::quoteExactInputSingleCall::abi_decode_returns(data, false)
                .ok()
                .map(|r| r.amountOut),
        }
    }
}

struct CandidateRoute {
    pair: WatchedPair,
    leg1: LegQuoter,
    leg2: LegQuoter,
    label: String,
    dir_label: &'static str,
    loan_wei: u128,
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
                Ok(_) => warn!("Monitor WebSocket stream ended; reconnecting in {}ms", cfg.poll_interval_ms),
                Err(e) => warn!("Monitor WebSocket disconnected ({e:#}); reconnecting in {}ms", cfg.poll_interval_ms),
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
    info!(
        rpc = %cfg.rpc_url,
        pairs = watchlist.len(),
        multicall3 = %cfg.multicall3,
        "Monitor running in Multicall3 batched HTTP mode"
    );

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
            Err(e) => error!("Monitor HTTP scan error: {e:#}"),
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
        match scan_watchlist(&provider, header.number, cfg, watchlist, tx).await {
            Ok((best_spread_bps, best_label)) => {
                if blocks_seen == 1 || blocks_seen % 5 == 0 {
                    info!(
                        block = header.number,
                        blocks_seen,
                        best_pair = %best_label,
                        best_spread_bps = format!("{best_spread_bps:.2}"),
                        "Monitor WS heartbeat"
                    );
                }
            }
            Err(e) => error!(block = header.number, "Monitor block scan error: {e:#}"),
        }
    }

    Ok(())
}

async fn execute_multicall_chunks<T, P>(
    provider: &P,
    multicall_addr: Address,
    calls: Vec<IMulticall3::Call3>,
) -> Result<Vec<IMulticall3::Result>>
where
    T: Transport + Clone,
    P: Provider<T>,
{
    let chunks: Vec<Vec<IMulticall3::Call3>> = calls
        .chunks(MULTICALL_CHUNK_SIZE)
        .map(|c| c.to_vec())
        .collect();

    let mc = IMulticall3::new(multicall_addr, provider);
    let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_MULTICALLS));
    let futs = chunks.into_iter().map(|chunk| {
        let mc_ref = &mc;
        let sem_ref = Arc::clone(&sem);
        async move {
            let _permit = sem_ref.acquire().await.ok();
            let res = mc_ref.aggregate3(chunk).call().await.map(|r| r.returnData);
            sleep(Duration::from_millis(120)).await;
            res
        }
    });

    let chunk_results = join_all(futs).await;
    let mut flat = Vec::new();
    for res in chunk_results {
        flat.extend(res?);
    }
    Ok(flat)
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
    let multicall_addr = Address::from_str(&cfg.multicall3).context("Invalid MULTICALL3")?;
    let v3_quoter = cfg.uniswap_v3_quoter.as_deref().and_then(|s| Address::from_str(s).ok());
    let v3_router = cfg
        .uniswap_v3_router
        .as_deref()
        .and_then(|s| Address::from_str(s).ok())
        .or(v3_quoter);
    let aero_router = cfg.aerodrome_router.as_deref().and_then(|s| Address::from_str(s).ok());
    let aero_factory = cfg.aerodrome_factory.as_deref().and_then(|s| Address::from_str(s).ok());
    let aero_cl_quoter = cfg.aero_cl_quoter.as_deref().and_then(|s| Address::from_str(s).ok());
    let aero_cl_router = cfg
        .aero_cl_router
        .as_deref()
        .and_then(|s| Address::from_str(s).ok())
        .or(aero_cl_quoter);

    let mut routes = Vec::new();
    for pair in watchlist {
        for &loan_wei in &cfg.loan_sizes_wei {
            let v2a = LegQuoter::V2 { router: pair.router_a };
            let v2b = LegQuoter::V2 { router: pair.router_b };

            routes.push(CandidateRoute {
                pair: pair.clone(),
                leg1: v2a,
                leg2: v2b,
                label: format!("{} V2A->V2B", pair.symbol),
                dir_label: "V2A->V2B",
                loan_wei,
            });
            routes.push(CandidateRoute {
                pair: pair.clone(),
                leg1: v2b,
                leg2: v2a,
                label: format!("{} V2B->V2A", pair.symbol),
                dir_label: "V2B->V2A",
                loan_wei,
            });

            if let (Some(q), Some(r)) = (v3_quoter, v3_router) {
                for fee in [100_u32, 500_u32, 3000_u32] {
                    let v3 = LegQuoter::V3 { quoter: q, router: r, fee };
                    for (v2, v2_name) in [(v2a, "V2A"), (v2b, "V2B")] {
                        routes.push(CandidateRoute {
                            pair: pair.clone(),
                            leg1: v3,
                            leg2: v2,
                            label: format!("{} V3({fee})->{v2_name}", pair.symbol),
                            dir_label: "V3->V2",
                            loan_wei,
                        });
                        routes.push(CandidateRoute {
                            pair: pair.clone(),
                            leg1: v2,
                            leg2: v3,
                            label: format!("{} {v2_name}->V3({fee})", pair.symbol),
                            dir_label: "V2->V3",
                            loan_wei,
                        });
                    }

                    if let (Some(ar), Some(af)) = (aero_router, aero_factory) {
                        let aero = LegQuoter::AeroV2 { router: ar, factory: af };
                        routes.push(CandidateRoute {
                            pair: pair.clone(),
                            leg1: aero,
                            leg2: v3,
                            label: format!("{} Aero->V3({fee})", pair.symbol),
                            dir_label: "Aero->V3",
                            loan_wei,
                        });
                        routes.push(CandidateRoute {
                            pair: pair.clone(),
                            leg1: v3,
                            leg2: aero,
                            label: format!("{} V3({fee})->Aero", pair.symbol),
                            dir_label: "V3->Aero",
                            loan_wei,
                        });
                    }

                    if let (Some(clq), Some(clr)) = (aero_cl_quoter, aero_cl_router) {
                        for ts in [1_i32, 50_i32, 100_i32, 200_i32] {
                            let acl = LegQuoter::AeroCl { quoter: clq, router: clr, tick_spacing: ts };
                            routes.push(CandidateRoute {
                                pair: pair.clone(),
                                leg1: acl,
                                leg2: v3,
                                label: format!("{} AeroCL({ts})->V3({fee})", pair.symbol),
                                dir_label: "AeroCL->V3",
                                loan_wei,
                            });
                            routes.push(CandidateRoute {
                                pair: pair.clone(),
                                leg1: v3,
                                leg2: acl,
                                label: format!("{} V3({fee})->AeroCL({ts})", pair.symbol),
                                dir_label: "V3->AeroCL",
                                loan_wei,
                            });
                        }
                    }
                }
            }
        }
    }

    if routes.is_empty() {
        return Ok((0.0, String::from("none")));
    }

    // Batch 1: All Leg 1 quotes via Multicall3
    let leg1_calls: Vec<IMulticall3::Call3> = routes
        .iter()
        .map(|rt| {
            let (target, call_data) =
                rt.leg1
                    .encode_quote(rt.pair.base_token, rt.pair.quote_token, U256::from(rt.loan_wei));
            IMulticall3::Call3 {
                target,
                allowFailure: true,
                callData: call_data,
            }
        })
        .collect();

    let leg1_res = execute_multicall_chunks(provider, multicall_addr, leg1_calls).await?;

    // Batch 2: All successful Leg 2 quotes via Multicall3
    let mut leg2_indices = Vec::new();
    let mut leg2_calls = Vec::new();
    for (idx, res) in leg1_res.into_iter().enumerate() {
        if !res.success {
            continue;
        }
        let rt = &routes[idx];
        let Some(mid_out) = rt.leg1.decode_amount_out(&res.returnData) else {
            continue;
        };
        if mid_out.is_zero() {
            continue;
        }
        let (target, call_data) = rt.leg2.encode_quote(rt.pair.quote_token, rt.pair.base_token, mid_out);
        leg2_indices.push(idx);
        leg2_calls.push(IMulticall3::Call3 {
            target,
            allowFailure: true,
            callData: call_data,
        });
    }

    if leg2_calls.is_empty() {
        return Ok((0.0, String::from("none")));
    }

    let leg2_res = execute_multicall_chunks(provider, multicall_addr, leg2_calls).await?;

    let mut best_spread_bps: f64 = f64::NEG_INFINITY;
    let mut best_label = String::from("none");

    for (pos, res) in leg2_res.into_iter().enumerate() {
        if !res.success {
            continue;
        }
        let rt = &routes[leg2_indices[pos]];
        let Some(final_out) = rt.leg2.decode_amount_out(&res.returnData) else {
            continue;
        };
        let final_wei: u128 = final_out.try_into().unwrap_or(u128::MAX);
        let spread_bps = ((final_wei as f64 - rt.loan_wei as f64) / rt.loan_wei as f64) * 10_000.0;

        if spread_bps > best_spread_bps {
            best_spread_bps = spread_bps;
            best_label = rt.label.clone();
        }

        if final_wei > rt.loan_wei {
            let signal = ArbitrageSignal {
                block_number,
                pair: rt.pair.clone(),
                first_router: rt.leg1.exec_router(),
                second_router: rt.leg2.exec_router(),
                direction_label: rt.dir_label,
                candidate_loan_wei: rt.loan_wei,
                expected_final_wei: final_wei,
            };
            if tx.send(signal).await.is_err() {
                break;
            }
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
