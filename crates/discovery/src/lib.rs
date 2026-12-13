use alloy::primitives::Address;
use alloy::providers::ProviderBuilder;
use alloy::sol;
use anyhow::{Context, Result};
use shared::config::SystemConfig;
use shared::types::WatchedPair;
use std::str::FromStr;
use tracing::{info, warn};

sol! {
    #[sol(rpc)]
    interface IUniswapV2Factory {
        function getPair(address tokenA, address tokenB) external view returns (address pair);
    }

    #[sol(rpc)]
    interface IUniswapV2Pair {
        function getReserves() external view returns (uint112 reserve0, uint112 reserve1, uint32 blockTimestampLast);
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

    for (idx, token_str) in cfg.target_tokens.iter().enumerate() {
        let token = match Address::from_str(token_str) {
            Ok(a) => a,
            Err(e) => {
                warn!(token = %token_str, "Skipping invalid token address: {e}");
                continue;
            }
        };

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

        if pair_a == Address::ZERO || pair_b == Address::ZERO {
            warn!(token = %token_str, ?pair_a, ?pair_b, "Pool missing on one factory; skipping");
            continue;
        }

        let res_a = IUniswapV2Pair::new(pair_a, &provider).getReserves().call().await;
        let res_b = IUniswapV2Pair::new(pair_b, &provider).getReserves().call().await;

        let alive_a = res_a.map(|r| r.reserve0 > 0 && r.reserve1 > 0).unwrap_or(false);
        let alive_b = res_b.map(|r| r.reserve0 > 0 && r.reserve1 > 0).unwrap_or(false);

        if !alive_a || !alive_b {
            warn!(token = %token_str, alive_a, alive_b, "Dead/zero-reserve pool filtered out");
            continue;
        }

        let symbol = format!("WETH/TOKEN_{idx}");
        info!(symbol = %symbol, token = %token_str, ?pair_a, ?pair_b, "Discovered active cross-DEX pair");
        active.push(WatchedPair {
            symbol,
            base_token: weth,
            quote_token: token,
            router_a,
            router_b,
        });
    }

    Ok(active)
}
