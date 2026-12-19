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

    // Route Multicall3 eth_call batches over HTTP RPC_URL to preserve WS free-tier CU limits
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
    while blk_rx.changed().await.is_ok() {
        let block_num = *blk_rx.borrow_and_update();
        if block_num == 0 {
            continue;
        }
        blocks_seen += 1;
        if blocks_seen > 1 && blocks_seen % cfg.scan_every_n_blocks != 0 {
            continue;
        }
        match scan_watchlist(&http_provider, block_num, cfg, watchlist, tx).await {
            Ok((best_spread_bps, best_label)) => {
                if blocks_seen == 1 || blocks_seen % 10 == 0 {
                    info!(
                        block = block_num,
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
    recv_handle.abort();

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

struct CandidateRoute {
    pair: WatchedPair,
    legs: Vec<QuoterLeg>,
    path_tokens: Vec<Address>,
    loan_decimals: u8,
    label: String,
    dir_label: &'static str,
    loan_wei: u128,
}

async fn evaluate_routes_multicall<T, P>(
    provider: &P,
    multicall_addr: Address,
    routes: &[CandidateRoute],
) -> Result<Vec<(usize, u128)>>
where
    T: Transport + Clone,
    P: Provider<T>,
{
    if routes.is_empty() {
        return Ok(Vec::new());
    }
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
            return Ok(Vec::new());
        }
    }

    Ok(active_states
        .into_iter()
        .map(|(idx, out)| (idx, out.try_into().unwrap_or(u128::MAX)))
        .collect())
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
    let pan_v3_quoter = cfg.pancake_v3_quoter.as_deref().and_then(|s| Address::from_str(s).ok());
    let pan_v3_router = cfg
        .pancake_v3_router
        .as_deref()
        .and_then(|s| Address::from_str(s).ok())
        .or(pan_v3_quoter);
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
        let p2 = vec![pair.base_token, pair.quote_token, pair.base_token];
        for &loan_wei in &cfg.loan_sizes_wei {
            let v2a = QuoterLeg::v2(pair.router_a);
            let v2b = QuoterLeg::v2(pair.router_b);

            routes.push(CandidateRoute {
                pair: pair.clone(),
                legs: vec![v2a, v2b],
                path_tokens: p2.clone(),
                loan_decimals: 18,
                label: format!("{} V2A->V2B", pair.symbol),
                dir_label: "V2A->V2B",
                loan_wei,
            });
            routes.push(CandidateRoute {
                pair: pair.clone(),
                legs: vec![v2b, v2a],
                path_tokens: p2.clone(),
                loan_decimals: 18,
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
                            loan_decimals: 18,
                            label: format!("{} V3({fee})->{v2_name}", pair.symbol),
                            dir_label: "V3->V2",
                            loan_wei,
                        });
                        routes.push(CandidateRoute {
                            pair: pair.clone(),
                            legs: vec![v2, v3],
                            path_tokens: p2.clone(),
                            loan_decimals: 18,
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
                            loan_decimals: 18,
                            label: format!("{} Aero->V3({fee})", pair.symbol),
                            dir_label: "Aero->V3",
                            loan_wei,
                        });
                        routes.push(CandidateRoute {
                            pair: pair.clone(),
                            legs: vec![v3, aero],
                            path_tokens: p2.clone(),
                            loan_decimals: 18,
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
                                loan_decimals: 18,
                                label: format!("{} AeroCL({ts})->V3({fee})", pair.symbol),
                                dir_label: "AeroCL->V3",
                                loan_wei,
                            });
                            routes.push(CandidateRoute {
                                pair: pair.clone(),
                                legs: vec![v3, acl],
                                path_tokens: p2.clone(),
                                loan_decimals: 18,
                                label: format!("{} V3({fee})->AeroCL({ts})", pair.symbol),
                                dir_label: "V3->AeroCL",
                                loan_wei,
                            });
                        }
                    }
                }
            }

            // PancakeSwap V3 <-> Uniswap V3 & Aerodrome CL (low-fee 1/5 bps pools)
            if let (Some(pq), Some(pr)) = (pan_v3_quoter, pan_v3_router) {
                for pfee in [100_u32, 500_u32] {
                    let pv3 = QuoterLeg::v3(pq, pr, pfee);
                    if let (Some(uq), Some(ur)) = (v3_quoter, v3_router) {
                        for ufee in [100_u32, 500_u32] {
                            let uv3 = QuoterLeg::v3(uq, ur, ufee);
                            routes.push(CandidateRoute {
                                pair: pair.clone(),
                                legs: vec![pv3, uv3],
                                path_tokens: p2.clone(),
                                loan_decimals: 18,
                                label: format!("{} PanV3({pfee})->V3({ufee})", pair.symbol),
                                dir_label: "PanV3->V3",
                                loan_wei,
                            });
                            routes.push(CandidateRoute {
                                pair: pair.clone(),
                                legs: vec![uv3, pv3],
                                path_tokens: p2.clone(),
                                loan_decimals: 18,
                                label: format!("{} V3({ufee})->PanV3({pfee})", pair.symbol),
                                dir_label: "V3->PanV3",
                                loan_wei,
                            });
                        }
                    }
                    if let (Some(clq), Some(clr)) = (aero_cl_quoter, aero_cl_router) {
                        for ts in [1_i32, 50_i32, 100_i32] {
                            let acl = QuoterLeg::aero_cl(clq, clr, ts);
                            routes.push(CandidateRoute {
                                pair: pair.clone(),
                                legs: vec![pv3, acl],
                                path_tokens: p2.clone(),
                                loan_decimals: 18,
                                label: format!("{} PanV3({pfee})->AeroCL({ts})", pair.symbol),
                                dir_label: "PanV3->AeroCL",
                                loan_wei,
                            });
                            routes.push(CandidateRoute {
                                pair: pair.clone(),
                                legs: vec![acl, pv3],
                                path_tokens: p2.clone(),
                                loan_decimals: 18,
                                label: format!("{} AeroCL({ts})->PanV3({pfee})", pair.symbol),
                                dir_label: "AeroCL->PanV3",
                                loan_wei,
                            });
                        }
                    }
                }
            }
        }
    }

    // Address-based lookups for 3-hop triangular routes and Balancer V2 USDC flash-loan routes
    let usdc_addr = Address::from_str("0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913").ok();
    let cbbtc_addr = Address::from_str("0xcbB7C0000ab88b473b1f5afd9ef808440eed33bf").ok();
    let virtual_addr = Address::from_str("0x0b3e328455c4059EEb9e3f84b5543F74E24e7E1b").ok();
    let aero_addr = Address::from_str("0x940181a94A35A4569E4529A3CDfB74e38FD98631").ok();

    let find_pair = |addr: Option<Address>| {
        addr.and_then(|a| watchlist.iter().find(|p| p.quote_token == a))
    };

    if let Some(usdc_pair) = find_pair(usdc_addr) {
        let weth = usdc_pair.base_token;
        let usdc = usdc_pair.quote_token;

        // 3-hop triangular routes: WETH -> USDC -> TOKEN -> WETH (and reverse)
        if let (Some(q), Some(r), Some(clq), Some(clr)) =
            (v3_quoter, v3_router, aero_cl_quoter, aero_cl_router)
        {
            let v3_100 = QuoterLeg::v3(q, r, 100);
            let v3_500 = QuoterLeg::v3(q, r, 500);
            let v3_3000 = QuoterLeg::v3(q, r, 3000);
            let acl_1 = QuoterLeg::aero_cl(clq, clr, 1);
            let acl_100 = QuoterLeg::aero_cl(clq, clr, 100);

            for (name, mid_pair) in [
                ("cbBTC", find_pair(cbbtc_addr)),
                ("VIRTUAL", find_pair(virtual_addr)),
                ("AERO", find_pair(aero_addr)),
            ] {
                let Some(tp) = mid_pair else { continue };
                let tok = tp.quote_token;
                for &loan_wei in &cfg.loan_sizes_wei {
                    routes.push(CandidateRoute {
                        pair: usdc_pair.clone(),
                        legs: vec![acl_100, v3_500, v3_100],
                        path_tokens: vec![weth, usdc, tok, weth],
                        loan_decimals: 18,
                        label: format!("TRI WETH->USDC->{name}->WETH"),
                        dir_label: "TRI_A",
                        loan_wei,
                    });
                    routes.push(CandidateRoute {
                        pair: tp.clone(),
                        legs: vec![acl_1, v3_500, v3_100],
                        path_tokens: vec![weth, tok, usdc, weth],
                        loan_decimals: 18,
                        label: format!("TRI WETH->{name}->USDC->WETH"),
                        dir_label: "TRI_B",
                        loan_wei,
                    });
                    if name == "AERO" || name == "VIRTUAL" {
                        routes.push(CandidateRoute {
                            pair: usdc_pair.clone(),
                            legs: vec![v3_100, acl_100, v3_3000],
                            path_tokens: vec![weth, usdc, tok, weth],
                            loan_decimals: 18,
                            label: format!("TRI2 WETH->USDC->{name}->WETH"),
                            dir_label: "TRI_A",
                            loan_wei,
                        });
                    }
                }
            }
        }

        // Balancer V2 0%-fee USDC flash-loan 2-hop routes (USDC -> TOKEN -> USDC)
        let usdc_loan_sizes: [u128; 4] = [100_000_000, 250_000_000, 500_000_000, 1_000_000_000];
        for (name, mid_pair) in [
            ("cbBTC", find_pair(cbbtc_addr)),
            ("VIRTUAL", find_pair(virtual_addr)),
            ("AERO", find_pair(aero_addr)),
        ] {
            let Some(tp) = mid_pair else { continue };
            let tok = tp.quote_token;
            let pu = vec![usdc, tok, usdc];
            for &loan_usdc in &usdc_loan_sizes {
                if let (Some(q), Some(r), Some(clq), Some(clr)) =
                    (v3_quoter, v3_router, aero_cl_quoter, aero_cl_router)
                {
                    for fee in [100_u32, 500_u32] {
                        let v3 = QuoterLeg::v3(q, r, fee);
                        for ts in [1_i32, 100_i32] {
                            let acl = QuoterLeg::aero_cl(clq, clr, ts);
                            routes.push(CandidateRoute {
                                pair: tp.clone(),
                                legs: vec![v3, acl],
                                path_tokens: pu.clone(),
                                loan_decimals: 6,
                                label: format!("USDC/{name} V3({fee})->AeroCL({ts})"),
                                dir_label: "USDC_V3->AeroCL",
                                loan_wei: loan_usdc,
                            });
                            routes.push(CandidateRoute {
                                pair: tp.clone(),
                                legs: vec![acl, v3],
                                path_tokens: pu.clone(),
                                loan_decimals: 6,
                                label: format!("USDC/{name} AeroCL({ts})->V3({fee})"),
                                dir_label: "USDC_AeroCL->V3",
                                loan_wei: loan_usdc,
                            });
                        }
                    }
                }
                if let (Some(pq), Some(pr), Some(uq), Some(ur)) =
                    (pan_v3_quoter, pan_v3_router, v3_quoter, v3_router)
                {
                    let pv3 = QuoterLeg::v3(pq, pr, 500);
                    let uv3 = QuoterLeg::v3(uq, ur, 500);
                    routes.push(CandidateRoute {
                        pair: tp.clone(),
                        legs: vec![pv3, uv3],
                        path_tokens: pu.clone(),
                        loan_decimals: 6,
                        label: format!("USDC/{name} PanV3(500)->V3(500)"),
                        dir_label: "USDC_PanV3->V3",
                        loan_wei: loan_usdc,
                    });
                    routes.push(CandidateRoute {
                        pair: tp.clone(),
                        legs: vec![uv3, pv3],
                        path_tokens: pu.clone(),
                        loan_decimals: 6,
                        label: format!("USDC/{name} V3(500)->PanV3(500)"),
                        dir_label: "USDC_V3->PanV3",
                        loan_wei: loan_usdc,
                    });
                }
            }
        }
    }

    if routes.is_empty() {
        return Ok((0.0, String::from("none")));
    }

    let mut stage1_results = evaluate_routes_multicall(provider, multicall_addr, &routes).await?;
    if stage1_results.is_empty() {
        return Ok((0.0, String::from("none")));
    }

    // Stage 2: Dynamic loan-size refinement (probe 0.6x, 0.8x, 1.25x, 1.6x, 2.0x) on top winning/near-winning routes
    let mut refine_candidates: Vec<(f64, usize)> = stage1_results
        .iter()
        .filter_map(|&(rt_idx, final_wei)| {
            let rt = &routes[rt_idx];
            let spread_bps = ((final_wei as f64 - rt.loan_wei as f64) / rt.loan_wei as f64) * 10_000.0;
            if spread_bps > -0.5 {
                Some((spread_bps, rt_idx))
            } else {
                None
            }
        })
        .collect();
    refine_candidates.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    refine_candidates.truncate(3);

    let mut fine_routes = Vec::new();
    for (_, rt_idx) in refine_candidates {
        let base_rt = &routes[rt_idx];
        for (num, den) in [(3_u128, 5_u128), (4, 5), (5, 4), (8, 5), (2, 1)] {
            let scaled = (base_rt.loan_wei.saturating_mul(num)) / den;
            if scaled == 0 || scaled == base_rt.loan_wei {
                continue;
            }
            fine_routes.push(CandidateRoute {
                pair: base_rt.pair.clone(),
                legs: base_rt.legs.clone(),
                path_tokens: base_rt.path_tokens.clone(),
                loan_decimals: base_rt.loan_decimals,
                label: base_rt.label.clone(),
                dir_label: base_rt.dir_label,
                loan_wei: scaled,
            });
        }
    }

    if !fine_routes.is_empty() {
        if let Ok(fine_res) = evaluate_routes_multicall(provider, multicall_addr, &fine_routes).await {
            let base_offset = routes.len();
            routes.extend(fine_routes);
            for (idx, out) in fine_res {
                stage1_results.push((base_offset + idx, out));
            }
        }
    }

    let mut best_spread_bps: f64 = f64::NEG_INFINITY;
    let mut best_label = String::from("none");
    // Deduplicate to only the single highest post-tax INR signal per (loan_token, quote_token)
    let mut best_per_pair: HashMap<(Address, Address), (f64, ArbitrageSignal)> = HashMap::new();

    for (rt_idx, final_wei) in stage1_results {
        let rt = &routes[rt_idx];
        let spread_bps = ((final_wei as f64 - rt.loan_wei as f64) / rt.loan_wei as f64) * 10_000.0;

        if spread_bps > best_spread_bps {
            best_spread_bps = spread_bps;
            best_label = rt.label.clone();
        }

        if final_wei > rt.loan_wei {
            let gain = final_wei - rt.loan_wei;
            let scale = 10_f64.powi(rt.loan_decimals as i32);
            let asset_inr = if rt.loan_decimals == 6 {
                cfg.usd_inr_rate
            } else {
                cfg.eth_inr_rate
            };
            let est_post_tax_inr = (gain as f64 / scale) * asset_inr * 0.688;
            let loan_token = rt.path_tokens[0];
            let key = (loan_token, rt.pair.quote_token);
            let replace = best_per_pair
                .get(&key)
                .map(|(best_inr, _)| est_post_tax_inr > *best_inr)
                .unwrap_or(true);

            if replace {
                let signal = ArbitrageSignal {
                    block_number,
                    pair: rt.pair.clone(),
                    legs: rt.legs.iter().map(|l| l.spec).collect(),
                    path_tokens: rt.path_tokens.clone(),
                    loan_decimals: rt.loan_decimals,
                    direction_label: rt.dir_label,
                    candidate_loan_wei: rt.loan_wei,
                    expected_final_wei: final_wei,
                };
                best_per_pair.insert(key, (est_post_tax_inr, signal));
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
