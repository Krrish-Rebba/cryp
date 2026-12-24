use alloy::primitives::Address;
use alloy::providers::ProviderBuilder;
use alloy::sol;
use anyhow::{Context, Result};
use shared::config::SystemConfig;
use shared::types::WatchedPair;
use std::collections::HashSet;
use std::str::FromStr;
use tracing::{info, warn};

const MIN_WETH_RESERVE_WEI: u128 = 10_000_000_000_000_000; // 0.01 WETH
const MAX_FACTORY_SCAN: u64 = 50;
const MAX_WATCHLIST_PAIRS: usize = 15;

sol! {
    #[sol(rpc)]
    interface IUniswapV2Factory {
        function getPair(address tokenA, address tokenB) external view returns (address pair);
        function allPairsLength() external view returns (uint256);
        function allPairs(uint256 index) external view returns (address pair);
    }

    #[sol(rpc)]
    interface IUniswapV2Pair {
        function token0() external view returns (address);
        function token1() external view returns (address);
        function getReserves() external view returns (uint112 reserve0, uint112 reserve1, uint32 blockTimestampLast);
    }

    #[sol(rpc)]
    interface IUniswapV3QuoterV2 {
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
}

pub async fn discover_active_pairs(cfg: &SystemConfig) -> Result<Vec<WatchedPair>> {
    let url = cfg.rpc_url.parse().context("Invalid RPC_URL")?;
    let provider = ProviderBuilder::new().on_http(url);

    let weth = Address::from_str(&cfg.weth_address).context("Invalid WETH_ADDRESS")?;
    let router_a = Address::from_str(&cfg.router_a).context("Invalid ROUTER_A")?;
    let router_b = Address::from_str(&cfg.router_b).context("Invalid ROUTER_B")?;
    let factory_a_addr = Address::from_str(&cfg.factory_a).context("Invalid FACTORY_A")?;
    let factory_b_addr = Address::from_str(&cfg.factory_b).context("Invalid FACTORY_B")?;

    let factory_a = IUniswapV2Factory::new(factory_a_addr, &provider);
    let factory_b = IUniswapV2Factory::new(factory_b_addr, &provider);

    let mut active = Vec::new();
    let mut seen_tokens = HashSet::new();

    // 1. Check explicitly configured TARGET_TOKENS first
    for (idx, token_str) in cfg.target_tokens.iter().enumerate() {
        let Ok(token) = Address::from_str(token_str) else {
            warn!(token = %token_str, "Skipping invalid token address");
            continue;
        };
        if !seen_tokens.insert(token) {
            continue;
        }
        if let Some(pair) = validate_cross_dex_pair(
            &provider,
            &factory_a,
            &factory_b,
            weth,
            token,
            router_a,
            router_b,
            cfg.uniswap_v3_quoter
                .as_deref()
                .and_then(|s| Address::from_str(s).ok()),
            format!("CFG_{idx}"),
        )
        .await
        {
            active.push(pair);
        }
    }

    // 2. Optional factory scan for long-tail WETH pairs (disabled by default for fast startup)
    if cfg.enable_factory_scan && active.len() < MAX_WATCHLIST_PAIRS {
        let scan_factory = if cfg.uniswap_v3_quoter.is_some() {
            &factory_a
        } else {
            &factory_b
        };
        if let Ok(len_res) = scan_factory.allPairsLength().call().await {
            let total: u64 = len_res._0.try_into().unwrap_or(0);
            let start = total.saturating_sub(MAX_FACTORY_SCAN);
            info!(
                factory_pairs = total,
                scanning_from = start,
                "Scanning recent factory pairs for long-tail WETH opportunities"
            );

            for idx in (start..total).rev() {
                if active.len() >= MAX_WATCHLIST_PAIRS {
                    break;
                }
                let Ok(pair_res) = scan_factory
                    .allPairs(alloy::primitives::U256::from(idx))
                    .call()
                    .await
                else {
                    continue;
                };
                let pair_addr = pair_res.pair;
                let pair_contract = IUniswapV2Pair::new(pair_addr, &provider);
                let (Ok(t0), Ok(t1)) = (
                    pair_contract.token0().call().await,
                    pair_contract.token1().call().await,
                ) else {
                    continue;
                };

                let other = if t0._0 == weth {
                    t1._0
                } else if t1._0 == weth {
                    t0._0
                } else {
                    continue;
                };

                if !seen_tokens.insert(other) {
                    continue;
                }

                if let Some(pair) = validate_cross_dex_pair(
                    &provider,
                    &factory_a,
                    &factory_b,
                    weth,
                    other,
                    router_a,
                    router_b,
                    cfg.uniswap_v3_quoter
                        .as_deref()
                        .and_then(|s| Address::from_str(s).ok()),
                    format!("LT_{idx}"),
                )
                .await
                {
                    active.push(pair);
                }
            }
        }
    }

    info!(total_active_pairs = active.len(), "Discovery finished");
    Ok(active)
}

#[allow(clippy::too_many_arguments)]
async fn validate_cross_dex_pair<
    P: alloy::providers::Provider<alloy::transports::http::Http<alloy::transports::http::Client>>,
>(
    provider: &P,
    factory_a: &IUniswapV2Factory::IUniswapV2FactoryInstance<
        alloy::transports::http::Http<alloy::transports::http::Client>,
        &P,
    >,
    factory_b: &IUniswapV2Factory::IUniswapV2FactoryInstance<
        alloy::transports::http::Http<alloy::transports::http::Client>,
        &P,
    >,
    weth: Address,
    token: Address,
    router_a: Address,
    router_b: Address,
    v3_quoter_addr: Option<Address>,
    symbol: String,
) -> Option<WatchedPair> {
    let pair_a = factory_a
        .getPair(weth, token)
        .call()
        .await
        .map(|r| r.pair)
        .unwrap_or(Address::ZERO);
    let pair_b = factory_b
        .getPair(weth, token)
        .call()
        .await
        .map(|r| r.pair)
        .unwrap_or(Address::ZERO);

    let ok_a = pair_a != Address::ZERO && has_min_weth_liquidity(provider, pair_a, weth).await;
    let ok_b = pair_b != Address::ZERO && has_min_weth_liquidity(provider, pair_b, weth).await;

    let mut v3_ok = false;
    if let Some(q_addr) = v3_quoter_addr {
        v3_ok = passes_v3_liquidity_check(provider, q_addr, weth, token).await;
    }

    if !ok_a && !ok_b && !v3_ok {
        return None;
    }

    info!(symbol = %symbol, ?token, ?pair_a, ?pair_b, v3_ok, "Discovered active cross-DEX pair");
    Some(WatchedPair {
        symbol,
        base_token: weth,
        quote_token: token,
        router_a,
        router_b,
    })
}

async fn passes_v3_liquidity_check<
    P: alloy::providers::Provider<alloy::transports::http::Http<alloy::transports::http::Client>>,
>(
    provider: &P,
    quoter_addr: Address,
    weth: Address,
    token: Address,
) -> bool {
    let quoter = IUniswapV3QuoterV2::new(quoter_addr, provider);
    let probe = alloy::primitives::U256::from(10_000_000_000_000_000_u128); // 0.01 WETH
    for fee in [100_u32, 500_u32, 3000_u32] {
        let Ok(buy) = quoter
            .quoteExactInputSingle(IUniswapV3QuoterV2::QuoteExactInputSingleParams {
                tokenIn: weth,
                tokenOut: token,
                amountIn: probe,
                fee: alloy::primitives::aliases::U24::from(fee),
                sqrtPriceLimitX96: alloy::primitives::U160::ZERO,
            })
            .call()
            .await
        else {
            continue;
        };
        if buy.amountOut.is_zero() {
            continue;
        }
        if let Ok(sell) = quoter
            .quoteExactInputSingle(IUniswapV3QuoterV2::QuoteExactInputSingleParams {
                tokenIn: token,
                tokenOut: weth,
                amountIn: buy.amountOut,
                fee: alloy::primitives::aliases::U24::from(fee),
                sqrtPriceLimitX96: alloy::primitives::U160::ZERO,
            })
            .call()
            .await
        {
            // Liquidity & price-impact check (note: QuoterV2 is arithmetic only; on-chain balanceOf delta guards fee-on-transfer)
            let min_return =
                (probe * alloy::primitives::U256::from(95)) / alloy::primitives::U256::from(100);
            if sell.amountOut >= min_return {
                return true;
            }
        }
    }
    false
}

async fn has_min_weth_liquidity<
    P: alloy::providers::Provider<alloy::transports::http::Http<alloy::transports::http::Client>>,
>(
    provider: &P,
    pair_addr: Address,
    weth: Address,
) -> bool {
    let pair = IUniswapV2Pair::new(pair_addr, provider);
    let (Ok(t0), Ok(res)) = (pair.token0().call().await, pair.getReserves().call().await) else {
        return false;
    };
    let r0: u128 = res.reserve0.to();
    let r1: u128 = res.reserve1.to();
    if r0 == 0 || r1 == 0 {
        return false;
    }
    let weth_reserve = if t0._0 == weth { r0 } else { r1 };
    weth_reserve >= MIN_WETH_RESERVE_WEI
}
