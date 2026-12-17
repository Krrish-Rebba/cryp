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
use shared::types::{ArbitrageSignal, DexKind, SwapLegSpec, WatchedPair};
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch, Semaphore};
use tokio::time::sleep;
use tracing::{error, info, warn};

const MULTICALL_CHUNK_SIZE: usize = 55;
const MAX_CONCURRENT_MULTICALLS: usize = 4;
const MAX_COMPOUNDED_LOAN_WEI: u128 = 5_000_000_000_000_000_000; // 5.0 WETH cap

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
struct QuoterLeg {
    spec: SwapLegSpec,
    quoter: Address,
}

impl QuoterLeg {
    fn v2(router: Address) -> Self {
        Self {
            spec: SwapLegSpec {
                kind: DexKind::UniswapV2,
                router,
                factory: Address::ZERO,
                fee_or_tick_spacing: 0,
                stable: false,
            },
            quoter: router,
        }
    }

    fn v3(quoter: Address, router: Address, fee: u32) -> Self {
        Self {
            spec: SwapLegSpec {
                kind: DexKind::UniswapV3,
                router,
                factory: Address::ZERO,
                fee_or_tick_spacing: fee as i32,
                stable: false,
            },
            quoter,
        }
    }

    fn aero_v2(router: Address, factory: Address) -> Self {
        Self {
            spec: SwapLegSpec {
                kind: DexKind::AerodromeV2,
                router,
                factory,
                fee_or_tick_spacing: 0,
                stable: false,
            },
            quoter: router,
        }
    }

    fn aero_cl(quoter: Address, router: Address, tick_spacing: i32) -> Self {
        Self {
            spec: SwapLegSpec {
                kind: DexKind::AerodromeCL,
                router,
                factory: Address::ZERO,
                fee_or_tick_spacing: tick_spacing,
                stable: false,
            },
            quoter,
        }
    }

    fn encode_quote(&self, token_in: Address, token_out: Address, amount_in: U256) -> (Address, Bytes) {
        match self.spec.kind {
            DexKind::UniswapV2 => {
                let data = IUniswapV2Router::getAmountsOutCall {
                    amountIn: amount_in,
                    path: vec![token_in, token_out],
                }
                .abi_encode();
                (self.quoter, Bytes::from(data))
            }
            DexKind::UniswapV3 => {
                let data = IQuoterV2::quoteExactInputSingleCall {
                    params: IQuoterV2::QuoteExactInputSingleParams {
                        tokenIn: token_in,
                        tokenOut: token_out,
                        amountIn: amount_in,
                        fee: U24::from(self.spec.fee_or_tick_spacing as u32),
                        sqrtPriceLimitX96: U160::ZERO,
                    },
                }
                .abi_encode();
                (self.quoter, Bytes::from(data))
            }
            DexKind::AerodromeV2 => {
                let data = IAeroRouter::getAmountsOutCall {
                    amountIn: amount_in,
                    routes: vec![IAeroRouter::Route {
                        from: token_in,
                        to: token_out,
                        stable: self.spec.stable,
                        factory: self.spec.factory,
                    }],
                }
                .abi_encode();
                (self.quoter, Bytes::from(data))
            }
            DexKind::AerodromeCL => {
                let ts = I24::try_from(self.spec.fee_or_tick_spacing).unwrap_or_default();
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
                (self.quoter, Bytes::from(data))
            }
        }
    }

    fn decode_amount_out(&self, data: &[u8]) -> Option<U256> {
        match self.spec.kind {
            DexKind::UniswapV2 => IUniswapV2Router::getAmountsOutCall::abi_decode_returns(data, false)
                .ok()
                .and_then(|r| r.amounts.get(1).copied()),
            DexKind::UniswapV3 => IQuoterV2::quoteExactInputSingleCall::abi_decode_returns(data, false)
                .ok()
                .map(|r| r.amountOut),
            DexKind::AerodromeV2 => IAeroRouter::getAmountsOutCall::abi_decode_returns(data, false)
                .ok()
                .and_then(|r| r.amounts.get(1).copied()),
            DexKind::AerodromeCL => IAeroClQuoter::quoteExactInputSingleCall::abi_decode_returns(data, false)
                .ok()
                .map(|r| r.amountOut),
        }
    }
}

struct CandidateRoute {
    pair: WatchedPair,
    legs: Vec<QuoterLeg>,
    path_tokens: Vec<Address>,
    label: String,
    dir_label: &'static str,
    loan_wei: u128,
}

pub async fn run_monitor(
    cfg: SystemConfig,
    watchlist: Vec<WatchedPair>,
    tx: mpsc::Sender<ArbitrageSignal>,
    cap_rx: watch::Receiver<f64>,
) -> Result<()> {
    if let Some(ws_url) = &cfg.ws_url {
        let mut consecutive_short_disconnects: u32 = 0;
        loop {
            let started = std::time::Instant::now();
            match run_ws_monitor(ws_url, &cfg, &watchlist, &tx, &cap_rx).await {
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
        let started = std::time::Instant::now();
        let block_num = provider.get_block_number().await.unwrap_or_default();
        let cap_inr = *cap_rx.borrow();
        match scan_watchlist(&provider, block_num, &cfg, &watchlist, &tx, cap_inr).await {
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
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let wait_ms = cfg.poll_interval_ms.saturating_sub(elapsed_ms).max(200);
        sleep(Duration::from_millis(wait_ms)).await;
    }
}

async fn run_ws_monitor(
    ws_url: &str,
    cfg: &SystemConfig,
    watchlist: &[WatchedPair],
    tx: &mpsc::Sender<ArbitrageSignal>,
    cap_rx: &watch::Receiver<f64>,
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
        let cap_inr = *cap_rx.borrow();
        match scan_watchlist(&provider, header.number, cfg, watchlist, tx, cap_inr).await {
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
    current_capital_inr: f64,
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

    let scale = if cfg.initial_capital_inr > 0.0 {
        (current_capital_inr / cfg.initial_capital_inr).max(1.0)
    } else {
        1.0
    };
    let effective_loans: Vec<u128> = cfg
        .loan_sizes_wei
        .iter()
        .map(|&base| (((base as f64) * scale) as u128).min(MAX_COMPOUNDED_LOAN_WEI))
        .collect();

    let mut routes = Vec::new();
    for pair in watchlist {
        let p2 = vec![pair.base_token, pair.quote_token, pair.base_token];
        for &loan_wei in &effective_loans {
            let v2a = QuoterLeg::v2(pair.router_a);
            let v2b = QuoterLeg::v2(pair.router_b);

            routes.push(CandidateRoute {
                pair: pair.clone(),
                legs: vec![v2a, v2b],
                path_tokens: p2.clone(),
                label: format!("{} V2A->V2B", pair.symbol),
                dir_label: "V2A->V2B",
                loan_wei,
            });
            routes.push(CandidateRoute {
                pair: pair.clone(),
                legs: vec![v2b, v2a],
                path_tokens: p2.clone(),
                label: format!("{} V2B->V2A", pair.symbol),
                dir_label: "V2B->V2A",
                loan_wei,
            });

            if let (Some(q), Some(r)) = (v3_quoter, v3_router) {
                for fee in [100_u32, 500_u32, 3000_u32] {
                    let v3 = QuoterLeg::v3(q, r, fee);
                    for (v2, v2_name) in [(v2a, "V2A"), (v2b, "V2B")] {
                        routes.push(CandidateRoute {
                            pair: pair.clone(),
                            legs: vec![v3, v2],
                            path_tokens: p2.clone(),
                            label: format!("{} V3({fee})->{v2_name}", pair.symbol),
                            dir_label: "V3->V2",
                            loan_wei,
                        });
                        routes.push(CandidateRoute {
                            pair: pair.clone(),
                            legs: vec![v2, v3],
                            path_tokens: p2.clone(),
                            label: format!("{} {v2_name}->V3({fee})", pair.symbol),
                            dir_label: "V2->V3",
                            loan_wei,
                        });
                    }

                    if let (Some(ar), Some(af)) = (aero_router, aero_factory) {
                        let aero = QuoterLeg::aero_v2(ar, af);
                        routes.push(CandidateRoute {
                            pair: pair.clone(),
                            legs: vec![aero, v3],
                            path_tokens: p2.clone(),
                            label: format!("{} Aero->V3({fee})", pair.symbol),
                            dir_label: "Aero->V3",
                            loan_wei,
                        });
                        routes.push(CandidateRoute {
                            pair: pair.clone(),
                            legs: vec![v3, aero],
                            path_tokens: p2.clone(),
                            label: format!("{} V3({fee})->Aero", pair.symbol),
                            dir_label: "V3->Aero",
                            loan_wei,
                        });
                    }

                    if let (Some(clq), Some(clr)) = (aero_cl_quoter, aero_cl_router) {
                        for ts in [1_i32, 50_i32, 100_i32] {
                            let acl = QuoterLeg::aero_cl(clq, clr, ts);
                            routes.push(CandidateRoute {
                                pair: pair.clone(),
                                legs: vec![acl, v3],
                                path_tokens: p2.clone(),
                                label: format!("{} AeroCL({ts})->V3({fee})", pair.symbol),
                                dir_label: "AeroCL->V3",
                                loan_wei,
                            });
                            routes.push(CandidateRoute {
                                pair: pair.clone(),
                                legs: vec![v3, acl],
                                path_tokens: p2.clone(),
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

    // Add 3-hop triangular routes on WETH -> USDC -> cbBTC -> WETH (and reverse)
    if let (Some(q), Some(r), Some(clq), Some(clr)) =
        (v3_quoter, v3_router, aero_cl_quoter, aero_cl_router)
    {
        if let (Some(usdc_pair), Some(cbbtc_pair)) = (
            watchlist.iter().find(|p| p.symbol == "CFG_0"),
            watchlist.iter().find(|p| p.symbol == "CFG_5"),
        ) {
            let weth = usdc_pair.base_token;
            let usdc = usdc_pair.quote_token;
            let cbbtc = cbbtc_pair.quote_token;
            let v3_100 = QuoterLeg::v3(q, r, 100);
            let v3_500 = QuoterLeg::v3(q, r, 500);
            let acl_1 = QuoterLeg::aero_cl(clq, clr, 1);
            let acl_100 = QuoterLeg::aero_cl(clq, clr, 100);

            for &loan_wei in &cfg.loan_sizes_wei {
                routes.push(CandidateRoute {
                    pair: usdc_pair.clone(),
                    legs: vec![acl_100, v3_500, v3_100],
                    path_tokens: vec![weth, usdc, cbbtc, weth],
                    label: "TRI WETH->USDC->cbBTC->WETH".to_string(),
                    dir_label: "TRI_A",
                    loan_wei,
                });
                routes.push(CandidateRoute {
                    pair: cbbtc_pair.clone(),
                    legs: vec![acl_1, v3_500, v3_100],
                    path_tokens: vec![weth, cbbtc, usdc, weth],
                    label: "TRI WETH->cbBTC->USDC->WETH".to_string(),
                    dir_label: "TRI_B",
                    loan_wei,
                });
            }
        }
    }

    if routes.is_empty() {
        return Ok((0.0, String::from("none")));
    }

    // Sequentially evaluate hops 0, 1, (and 2 for 3-hop) via Multicall3
    let max_hops = routes.iter().map(|r| r.legs.len()).max().unwrap_or(2);
    let mut active_states: Vec<(usize, U256)> = routes
        .iter()
        .enumerate()
        .map(|(i, r)| (i, U256::from(r.loan_wei)))
        .collect();

    for hop in 0..max_hops {
        let mut hop_indices = Vec::new();
        let mut hop_calls = Vec::new();

        for &(rt_idx, amount_in) in &active_states {
            let rt = &routes[rt_idx];
            if hop >= rt.legs.len() {
                continue;
            }
            let (target, call_data) = rt.legs[hop].encode_quote(
                rt.path_tokens[hop],
                rt.path_tokens[hop + 1],
                amount_in,
            );
            hop_indices.push(rt_idx);
            hop_calls.push(IMulticall3::Call3 {
                target,
                allowFailure: true,
                callData: call_data,
            });
        }

        if hop_calls.is_empty() {
            break;
        }

        let hop_res = execute_multicall_chunks(provider, multicall_addr, hop_calls).await?;
        let mut next_states: Vec<(usize, U256)> = Vec::new();

        // Preserve any 2-hop routes already finished when advancing to hop 2
        for &(rt_idx, amt) in &active_states {
            if routes[rt_idx].legs.len() <= hop {
                next_states.push((rt_idx, amt));
            }
        }

        for (pos, res) in hop_res.into_iter().enumerate() {
            if !res.success {
                continue;
            }
            let rt_idx = hop_indices[pos];
            let Some(out) = routes[rt_idx].legs[hop].decode_amount_out(&res.returnData) else {
                continue;
            };
            if !out.is_zero() {
                next_states.push((rt_idx, out));
            }
        }

        active_states = next_states;
        if active_states.is_empty() {
            return Ok((0.0, String::from("none")));
        }
    }

    let mut best_spread_bps: f64 = f64::NEG_INFINITY;
    let mut best_label = String::from("none");
    // Deduplicate to only the single highest-gain signal per (block, pair/direction_group)
    let mut best_per_pair: HashMap<Address, (u128, ArbitrageSignal)> = HashMap::new();

    for (rt_idx, final_out) in active_states {
        let rt = &routes[rt_idx];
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
                let signal = ArbitrageSignal {
                    block_number,
                    pair: rt.pair.clone(),
                    legs: rt.legs.iter().map(|l| l.spec).collect(),
                    path_tokens: rt.path_tokens.clone(),
                    direction_label: rt.dir_label,
                    candidate_loan_wei: rt.loan_wei,
                    expected_final_wei: final_wei,
                };
                best_per_pair.insert(key, (gain, signal));
            }
        }
    }

    for (_, (_, signal)) in best_per_pair {
        if tx.send(signal).await.is_err() {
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
