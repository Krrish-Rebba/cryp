use alloy::eips::BlockId;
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
use shared::types::{ArbitrageSignal, DexKind, PipelineTelemetryEvent, SwapLegSpec, WatchedPair};
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch, Semaphore};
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
        function getBlockNumber() external view returns (uint256 blockNumber);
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
    AeroV2 { router: Address, factory: Address, stable: bool },
    AeroCl { quoter: Address, router: Address, tick_spacing: i32 },
}

impl LegQuoter {
    fn to_spec(&self) -> SwapLegSpec {
        match *self {
            LegQuoter::V2 { router } => SwapLegSpec {
                kind: DexKind::UniswapV2,
                router,
                factory: Address::ZERO,
                fee_or_tick_spacing: 0,
                stable: false,
            },
            LegQuoter::V3 { router, fee, .. } => SwapLegSpec {
                kind: DexKind::UniswapV3,
                router,
                factory: Address::ZERO,
                fee_or_tick_spacing: fee as i32,
                stable: false,
            },
            LegQuoter::AeroV2 { router, factory, stable } => SwapLegSpec {
                kind: DexKind::AerodromeV2,
                router,
                factory,
                fee_or_tick_spacing: 0,
                stable,
            },
            LegQuoter::AeroCl { router, tick_spacing, .. } => SwapLegSpec {
                kind: DexKind::AerodromeCL,
                router,
                factory: Address::ZERO,
                fee_or_tick_spacing: tick_spacing,
                stable: false,
            },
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
            LegQuoter::AeroV2 { router, factory, stable } => {
                let data = IAeroRouter::getAmountsOutCall {
                    amountIn: amount_in,
                    routes: vec![IAeroRouter::Route {
                        from: token_in,
                        to: token_out,
                        stable,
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

/// Cheap in-memory pre-filter executed before RPC-heavy simulation (`eth_estimateGas` / L1 oracle).
/// Eliminates zero-edge or sub-gas candidates in <1us without blocking the detection path.
pub fn passes_cheap_prefilter(
    loan_wei: u128,
    expected_final_wei: u128,
    min_net_profit_inr: f64,
    eth_inr_rate: f64,
    min_gas_price_wei_floor: u128,
) -> (bool, u128, u128) {
    if expected_final_wei <= loan_wei {
        return (false, 0, 0);
    }
    let gross_wei = expected_final_wei - loan_wei;
    let l2_floor_wei = 150_000_u128.saturating_mul(min_gas_price_wei_floor);
    let post_tax_factor = 1.0 / (1.0 - 0.312);
    let min_gross_eth = if eth_inr_rate > 0.0 {
        (min_net_profit_inr.max(0.0) * post_tax_factor) / eth_inr_rate
    } else {
        0.0
    };
    let min_net_floor_wei = (min_gross_eth * 1e18_f64).round() as u128;
    let min_cost_floor_wei = l2_floor_wei.saturating_add(min_net_floor_wei);
    (gross_wei >= min_cost_floor_wei, gross_wei, min_cost_floor_wei)
}

pub async fn run_monitor(
    cfg: SystemConfig,
    watchlist: Vec<WatchedPair>,
    tx: mpsc::Sender<ArbitrageSignal>,
    mut shutdown_rx: watch::Receiver<bool>,
    latest_block_tx: watch::Sender<u64>,
    telemetry_tx: Option<mpsc::Sender<PipelineTelemetryEvent>>,
) -> Result<()> {
    if let Some(ws_url) = &cfg.ws_url {
        let mut consecutive_short_disconnects: u32 = 0;
        loop {
            if *shutdown_rx.borrow() {
                return Ok(());
            }
            let started = Instant::now();
            match run_ws_monitor(
                ws_url,
                &cfg,
                &watchlist,
                &tx,
                &mut shutdown_rx,
                &latest_block_tx,
                telemetry_tx.as_ref(),
            )
            .await
            {
                Ok(_) => warn!("Monitor WebSocket stream ended; reconnecting in {}ms", cfg.poll_interval_ms),
                Err(e) => warn!("Monitor WebSocket disconnected ({e:#}); reconnecting in {}ms", cfg.poll_interval_ms),
            }
            if *shutdown_rx.borrow() {
                return Ok(());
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
        if *shutdown_rx.borrow() {
            info!("Monitor received shutdown signal; exiting");
            break;
        }
        poll_count += 1;
        let started = Instant::now();
        match scan_watchlist(&provider, 0, None, &cfg, &watchlist, &tx, telemetry_tx.as_ref()).await {
            Ok((blk, best_spread_bps, best_label)) => {
                if blk > 0 {
                    let _ = latest_block_tx.send(blk);
                }
                if poll_count == 1 || poll_count % 5 == 0 {
                    info!(
                        poll = poll_count,
                        block = blk,
                        pairs = watchlist.len(),
                        best_pair = %best_label,
                        best_spread_bps = format!("{best_spread_bps:.2}"),
                        "Monitor HTTP heartbeat"
                    );
                }
            }
            Err(e) => error!("Monitor HTTP scan error: {e:#}"),
        }
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let wait_ms = cfg.poll_interval_ms.saturating_sub(elapsed_ms).max(200);
        sleep(Duration::from_millis(wait_ms)).await;
    }
    Ok(())
}

async fn run_ws_monitor(
    ws_url: &str,
    cfg: &SystemConfig,
    watchlist: &[WatchedPair],
    tx: &mpsc::Sender<ArbitrageSignal>,
    shutdown_rx: &mut watch::Receiver<bool>,
    latest_block_tx: &watch::Sender<u64>,
    telemetry_tx: Option<&mpsc::Sender<PipelineTelemetryEvent>>,
) -> Result<()> {
    let provider = ProviderBuilder::new()
        .on_ws(WsConnect::new(ws_url))
        .await
        .context("Failed to connect monitor WebSocket")?;

    let http_url = cfg.rpc_url.parse().context("Invalid RPC_URL")?;
    let http_provider = ProviderBuilder::new().on_http(http_url);

    let mut sub = provider
        .subscribe_blocks()
        .await
        .context("Failed to subscribe to newHeads")?;

    info!(ws = %ws_url, rpc = %cfg.rpc_url, pairs = watchlist.len(), "Monitor subscribed to live L2 blocks");

    let (blk_tx, mut blk_rx) = watch::channel::<u64>(0);
    let recv_handle = tokio::spawn(async move {
        while let Ok(header) = sub.recv().await {
            let _ = blk_tx.send(header.number);
        }
    });

    let mut blocks_seen: u64 = 0;
    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            changed = blk_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let block_num = *blk_rx.borrow_and_update();
                if block_num == 0 {
                    continue;
                }
                let ingested_at = Instant::now();
                let _ = latest_block_tx.send(block_num);
                blocks_seen += 1;
                match scan_watchlist(&http_provider, block_num, Some(ingested_at), cfg, watchlist, tx, telemetry_tx).await {
                    Ok((blk, best_spread_bps, best_label)) => {
                        if blk > block_num {
                            let _ = latest_block_tx.send(blk);
                        }
                        if blocks_seen == 1 || blocks_seen % 5 == 0 {
                            info!(
                                block = blk,
                                blocks_seen,
                                best_pair = %best_label,
                                best_spread_bps = format!("{best_spread_bps:.2}"),
                                "Monitor WS heartbeat"
                            );
                        }
                    }
                    Err(e) => error!(block = block_num, "Monitor block scan error: {e:#}"),
                }
            }
        }
    }
    recv_handle.abort();
    Ok(())
}

async fn execute_multicall_chunks<T, P>(
    provider: &P,
    multicall_addr: Address,
    calls: Vec<IMulticall3::Call3>,
    block_id: Option<BlockId>,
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
            let call = mc_ref.aggregate3(chunk);
            let res = match block_id {
                Some(bid) => call.block(bid).call().await.map(|r| r.returnData),
                None => call.call().await.map(|r| r.returnData),
            };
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

pub async fn scan_watchlist_at_block<T, P>(
    provider: &P,
    block_number: u64,
    cfg: &SystemConfig,
    watchlist: &[WatchedPair],
) -> Result<(u64, f64, String, Vec<ArbitrageSignal>)>
where
    T: Transport + Clone,
    P: Provider<T>,
{
    scan_watchlist_inner(
        provider,
        block_number,
        Some(BlockId::number(block_number)),
        None,
        cfg,
        watchlist,
        None,
    )
    .await
}

async fn scan_watchlist<T, P>(
    provider: &P,
    ws_block_hint: u64,
    ingested_at: Option<Instant>,
    cfg: &SystemConfig,
    watchlist: &[WatchedPair],
    tx: &mpsc::Sender<ArbitrageSignal>,
    telemetry_tx: Option<&mpsc::Sender<PipelineTelemetryEvent>>,
) -> Result<(u64, f64, String)>
where
    T: Transport + Clone,
    P: Provider<T>,
{
    let (blk, best_bps, best_label, signals) =
        scan_watchlist_inner(provider, ws_block_hint, None, ingested_at, cfg, watchlist, telemetry_tx).await?;
    for signal in signals {
        if tx.send(signal).await.is_err() {
            break;
        }
    }
    Ok((blk, best_bps, best_label))
}

async fn scan_watchlist_inner<T, P>(
    provider: &P,
    ws_block_hint: u64,
    block_id: Option<BlockId>,
    ingested_at: Option<Instant>,
    cfg: &SystemConfig,
    watchlist: &[WatchedPair],
    telemetry_tx: Option<&mpsc::Sender<PipelineTelemetryEvent>>,
) -> Result<(u64, f64, String, Vec<ArbitrageSignal>)>
where
    T: Transport + Clone,
    P: Provider<T>,
{
    let scan_started = Instant::now();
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
                        for stable in [false, true] {
                            let aero = LegQuoter::AeroV2 { router: ar, factory: af, stable };
                            routes.push(CandidateRoute {
                                pair: pair.clone(),
                                leg1: aero,
                                leg2: v3,
                                label: format!("{} Aero({stable})->V3({fee})", pair.symbol),
                                dir_label: "Aero->V3",
                                loan_wei,
                            });
                            routes.push(CandidateRoute {
                                pair: pair.clone(),
                                leg1: v3,
                                leg2: aero,
                                label: format!("{} V3({fee})->Aero({stable})", pair.symbol),
                                dir_label: "V3->Aero",
                                loan_wei,
                            });
                        }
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
        return Ok((ws_block_hint, 0.0, String::from("none"), Vec::new()));
    }

    // Batch 1: Prepend getBlockNumber so quotes and block number are atomic on the same RPC block
    let mut leg1_calls = Vec::with_capacity(routes.len() + 1);
    leg1_calls.push(IMulticall3::Call3 {
        target: multicall_addr,
        allowFailure: true,
        callData: Bytes::from(IMulticall3::getBlockNumberCall {}.abi_encode()),
    });
    for rt in &routes {
        let (target, call_data) =
            rt.leg1
                .encode_quote(rt.pair.base_token, rt.pair.quote_token, U256::from(rt.loan_wei));
        leg1_calls.push(IMulticall3::Call3 {
            target,
            allowFailure: true,
            callData: call_data,
        });
    }

    let mut leg1_res = execute_multicall_chunks(provider, multicall_addr, leg1_calls, block_id).await?;
    let block_number = if let Some(blk_res) = leg1_res.first() {
        if blk_res.success {
            IMulticall3::getBlockNumberCall::abi_decode_returns(&blk_res.returnData, false)
                .ok()
                .and_then(|r| r.blockNumber.try_into().ok())
                .unwrap_or(ws_block_hint)
        } else {
            ws_block_hint
        }
    } else {
        ws_block_hint
    };
    if !leg1_res.is_empty() {
        leg1_res.remove(0);
    }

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
        return Ok((block_number, 0.0, String::from("none"), Vec::new()));
    }

    let leg2_res = execute_multicall_chunks(provider, multicall_addr, leg2_calls, block_id).await?;

    let mut best_spread_bps: f64 = f64::NEG_INFINITY;
    let mut best_label = String::from("none");
    // Deduplicate to only the single highest-gain (route, loan_size) per pair per block
    let mut best_per_pair: HashMap<Address, (u128, ArbitrageSignal)> = HashMap::new();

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
            let gain = final_wei - rt.loan_wei;
            let key = rt.pair.quote_token;
            let replace = best_per_pair
                .get(&key)
                .map(|(best_gain, _)| gain > *best_gain)
                .unwrap_or(true);
            if replace {
                let now = Instant::now();
                let ingest_to_detect_us = ingested_at
                    .map(|t| now.saturating_duration_since(t).as_micros() as u64)
                    .unwrap_or(0);
                let signal = ArbitrageSignal {
                    block_number,
                    pair: rt.pair.clone(),
                    leg1: rt.leg1.to_spec(),
                    leg2: rt.leg2.to_spec(),
                    direction_label: rt.dir_label,
                    candidate_loan_wei: rt.loan_wei,
                    expected_final_wei: final_wei,
                    detected_at: now,
                    ingest_to_detect_us,
                };
                best_per_pair.insert(key, (gain, signal));
            }
        }
    }

    let raw_candidates = best_per_pair.len();
    let mut signals = Vec::with_capacity(raw_candidates);
    for (_, (_, sig)) in best_per_pair {
        let pre_started = Instant::now();
        // Base L2 gas price floor ~0.001 gwei (1_000_000 wei)
        let (ok, gross_wei, floor_wei) = passes_cheap_prefilter(
            sig.candidate_loan_wei,
            sig.expected_final_wei,
            cfg.min_net_profit_inr,
            cfg.eth_inr_rate,
            1_000_000,
        );
        if ok {
            signals.push(sig);
        } else if let Some(telem) = telemetry_tx {
            let _ = telem.try_send(PipelineTelemetryEvent::SignalFilteredOut {
                block_number,
                symbol: sig.pair.symbol,
                gross_wei,
                min_cost_floor_wei: floor_wei,
                prefilter_us: pre_started.elapsed().as_micros() as u64,
            });
        }
    }

    let final_spread = if best_spread_bps.is_finite() {
        best_spread_bps
    } else {
        0.0
    };
    if let Some(telem) = telemetry_tx {
        let _ = telem.try_send(PipelineTelemetryEvent::BlockScanned {
            block_number,
            pairs: watchlist.len(),
            scan_us: scan_started.elapsed().as_micros() as u64,
            raw_candidates,
            prefiltered_candidates: signals.len(),
            best_spread_bps: final_spread,
        });
    }

    Ok((
        block_number,
        final_spread,
        best_label,
        signals,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_leg_quoter_to_spec_preserves_metadata() {
        let q = Address::repeat_byte(0x11);
        let r = Address::repeat_byte(0x22);
        let f = Address::repeat_byte(0x33);

        let v3 = LegQuoter::V3 { quoter: q, router: r, fee: 500 };
        let spec_v3 = v3.to_spec();
        assert_eq!(spec_v3.kind, DexKind::UniswapV3);
        assert_eq!(spec_v3.router, r);
        assert_eq!(spec_v3.fee_or_tick_spacing, 500);

        let aero = LegQuoter::AeroV2 { router: r, factory: f, stable: true };
        let spec_aero = aero.to_spec();
        assert_eq!(spec_aero.kind, DexKind::AerodromeV2);
        assert_eq!(spec_aero.factory, f);
        assert!(spec_aero.stable);

        let acl = LegQuoter::AeroCl { quoter: q, router: r, tick_spacing: 100 };
        let spec_acl = acl.to_spec();
        assert_eq!(spec_acl.kind, DexKind::AerodromeCL);
        assert_eq!(spec_acl.fee_or_tick_spacing, 100);
    }

    #[test]
    fn test_v3_and_v2_return_decoding() {
        let v3_leg = LegQuoter::V3 {
            quoter: Address::ZERO,
            router: Address::ZERO,
            fee: 100,
        };
        let encoded_v3 = IQuoterV2::quoteExactInputSingleCall::abi_encode_returns(&(
            U256::from(123_456_u64),
            alloy::primitives::aliases::U160::ZERO,
            0_u32,
            U256::ZERO,
        ));
        assert_eq!(
            v3_leg.decode_amount_out(&Bytes::from(encoded_v3)),
            Some(U256::from(123_456_u64))
        );

        let v2_leg = LegQuoter::V2 { router: Address::ZERO };
        let encoded_v2 = IUniswapV2Router::getAmountsOutCall::abi_encode_returns(&(vec![
            U256::from(100_u64),
            U256::from(999_u64),
        ],));
        assert_eq!(
            v2_leg.decode_amount_out(&Bytes::from(encoded_v2)),
            Some(U256::from(999_u64))
        );
    }

    #[test]
    fn test_cheap_prefilter_eliminates_sub_cost_noise() {
        // Zero or negative spread -> rejected immediately
        let (ok, gross, _) = passes_cheap_prefilter(1_000_000, 1_000_000, 0.5, 200_000.0, 1_000_000);
        assert!(!ok);
        assert_eq!(gross, 0);

        // Tiny 10_000 wei gain cannot cover 150k gas * 1_000_000 wei/gas + INR 0.50 floor
        let (ok2, _, floor2) = passes_cheap_prefilter(
            1_000_000_000_000_000_000,
            1_000_000_000_000_010_000,
            0.5,
            200_000.0,
            1_000_000,
        );
        assert!(!ok2);
        assert!(floor2 > 10_000);

        // Substantial 0.01 ETH gain easily passes cheap pre-filter to reach simulator
        let (ok3, gross3, floor3) = passes_cheap_prefilter(
            1_000_000_000_000_000_000,
            1_010_000_000_000_000_000,
            0.5,
            200_000.0,
            1_000_000,
        );
        assert!(ok3);
        assert!(gross3 > floor3);
    }
}
