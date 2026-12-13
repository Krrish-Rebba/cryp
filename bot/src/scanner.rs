use crate::config::BotConfig;
use crate::logger::TaxLogger;
use crate::tax::evaluate_profitability;
use alloy::network::EthereumWallet;
use alloy::primitives::{Address, U256};
use alloy::providers::{Provider, ProviderBuilder, WsConnect};
use alloy::signers::local::PrivateKeySigner;
use alloy::sol;
use alloy::transports::Transport;
use anyhow::{Context, Result};
use chrono::Utc;
use std::str::FromStr;
use tracing::{error, info, warn};

const PAPER_FALLBACK_GAS_UNITS: u64 = 350_000;

sol! {
    #[sol(rpc)]
    interface IUniswapV2Router {
        function getAmountsOut(uint256 amountIn, address[] calldata path) external view returns (uint256[] memory amounts);
    }

    #[sol(rpc)]
    interface IFlashLoanArbitrage {
        function executeArbitrage(
            address _asset,
            uint256 _amount,
            address _routerA,
            address _routerB,
            address _tokenOut,
            uint256 _minProfit
        ) external;
    }
}

pub async fn run_ws_loop(cfg: &BotConfig, logger: &TaxLogger) -> Result<()> {
    let ws_url = cfg
        .ws_url
        .as_deref()
        .context("WS_URL must be set for WebSocket mode")?;

    let signer: PrivateKeySigner = cfg.private_key.parse().context("Invalid PRIVATE_KEY")?;
    let wallet = EthereumWallet::from(signer);
    let provider = ProviderBuilder::new()
        .with_recommended_fillers()
        .wallet(wallet)
        .on_ws(WsConnect::new(ws_url))
        .await
        .context("Failed to connect WebSocket provider")?;

    // Subscribe to new block headers (1 event per L2 block, avoids public RPC rate limits)
    let mut sub = provider
        .subscribe_blocks()
        .await
        .context("Failed to subscribe to newHeads")?;

    info!(ws = %ws_url, "Subscribed to live L2 block headers");

    while let Ok(header) = sub.recv().await {
        info!(block = header.number, "Scanning new block");
        if let Err(e) = scan_all_pairs(&provider, cfg, logger).await {
            error!("WebSocket scan error: {e:#}");
        }
    }

    Ok(())
}

pub async fn run_http_cycle(cfg: &BotConfig, logger: &TaxLogger) -> Result<()> {
    let signer: PrivateKeySigner = cfg.private_key.parse().context("Invalid PRIVATE_KEY")?;
    let wallet = EthereumWallet::from(signer);
    let url = cfg.rpc_url.parse().context("Invalid RPC_URL")?;

    let provider = ProviderBuilder::new()
        .with_recommended_fillers()
        .wallet(wallet)
        .on_http(url);

    scan_all_pairs(&provider, cfg, logger).await
}

async fn scan_all_pairs<T, P>(
    provider: &P,
    cfg: &BotConfig,
    logger: &TaxLogger,
) -> Result<()>
where
    T: Transport + Clone,
    P: Provider<T>,
{
    let router_a = Address::from_str(&cfg.router_a).context("Invalid ROUTER_A")?;
    let router_b = Address::from_str(&cfg.router_b).context("Invalid ROUTER_B")?;
    let weth = Address::from_str(&cfg.weth_address).context("Invalid WETH_ADDRESS")?;
    let arb_addr = Address::from_str(&cfg.contract_address).context("Invalid CONTRACT_ADDRESS")?;

    for token_str in &cfg.target_tokens {
        let token = Address::from_str(token_str)
            .with_context(|| format!("Invalid target token address: {token_str}"))?;

        // Scan both directions: A -> B and B -> A
        for (first_router, second_router, dir_label) in [
            (router_a, router_b, "A->B"),
            (router_b, router_a, "B->A"),
        ] {
            if let Err(e) = evaluate_direction(
                provider,
                cfg,
                logger,
                arb_addr,
                first_router,
                second_router,
                weth,
                token,
                token_str,
                dir_label,
            )
            .await
            {
                warn!(token = %token_str, dir = dir_label, "Quote/sim skipped: {e}");
            }
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn evaluate_direction<T, P>(
    provider: &P,
    cfg: &BotConfig,
    logger: &TaxLogger,
    arb_addr: Address,
    first_router: Address,
    second_router: Address,
    weth: Address,
    token: Address,
    token_str: &str,
    dir_label: &str,
) -> Result<()>
where
    T: Transport + Clone,
    P: Provider<T>,
{
    let r1 = IUniswapV2Router::new(first_router, provider);
    let r2 = IUniswapV2Router::new(second_router, provider);
    let arb_contract = IFlashLoanArbitrage::new(arb_addr, provider);
    let loan_u256 = U256::from(cfg.loan_amount_wei);

    let amounts1 = r1
        .getAmountsOut(loan_u256, vec![weth, token])
        .call()
        .await?
        .amounts;
    let token_out = *amounts1.get(1).context("Missing leg-1 output")?;

    let amounts2 = r2
        .getAmountsOut(token_out, vec![token, weth])
        .call()
        .await?
        .amounts;
    let final_weth = *amounts2.get(1).context("Missing leg-2 output")?;
    let final_weth_u128: u128 = final_weth.try_into().unwrap_or(u128::MAX);

    if final_weth_u128 <= cfg.loan_amount_wei {
        return Ok(());
    }

    let gas_price = provider.get_gas_price().await?;
    let aave_fee = (cfg.loan_amount_wei * cfg.aave_fee_bps) / 10_000;
    let min_contract_profit = U256::from(aave_fee + cfg.min_post_tax_profit_wei);

    let call_builder = arb_contract.executeArbitrage(
        weth,
        loan_u256,
        first_router,
        second_router,
        token,
        min_contract_profit,
    );

    let estimated_gas = match call_builder.estimate_gas().await {
        Ok(g) => g,
        Err(e) => {
            if cfg.dry_run {
                warn!(
                    token = %token_str,
                    dir = dir_label,
                    "estimateGas unavailable in DRY_RUN ({e}); using conservative fallback ({PAPER_FALLBACK_GAS_UNITS} gas)"
                );
                PAPER_FALLBACK_GAS_UNITS
            } else {
                warn!(token = %token_str, dir = dir_label, "estimateGas reverted: {e}");
                return Ok(());
            }
        }
    };

    let gas_cost_wei = estimated_gas as u128 * gas_price;
    let breakdown = evaluate_profitability(
        cfg.loan_amount_wei,
        final_weth_u128,
        cfg.aave_fee_bps,
        gas_cost_wei,
        cfg.min_post_tax_profit_wei,
    );

    if !breakdown.is_profitable {
        return Ok(());
    }

    info!(
        token = %token_str,
        dir = dir_label,
        gross_gain_wei = breakdown.gross_swap_gain,
        india_tax_wei = breakdown.india_tax,
        post_tax_net_wei = breakdown.post_tax_net,
        "Profitable post-tax arbitrage opportunity"
    );

    if cfg.dry_run {
        let paper_id = format!("PAPER_{}_{}", dir_label, Utc::now().timestamp_millis());
        let block_num = provider.get_block_number().await.unwrap_or_default();
        info!(paper_id = %paper_id, block = block_num, "DRY_RUN paper trade recorded");
        if let Err(e) = logger.record_trade(
            &paper_id,
            block_num,
            &cfg.weth_address,
            token_str,
            &breakdown,
            cfg.eth_inr_rate,
        ) {
            error!("Failed to log paper trade: {e}");
        }
        return Ok(());
    }

    let gas_limit = (estimated_gas * 120) / 100;
    let pending = call_builder.gas(gas_limit).send().await?;
    let tx_hash = format!("{:#x}", pending.tx_hash());
    let receipt = pending.get_receipt().await?;
    let block_num = receipt.block_number.unwrap_or_default();

    info!(tx_hash = %tx_hash, block = block_num, "Live arbitrage confirmed");
    if let Err(e) = logger.record_trade(
        &tx_hash,
        block_num,
        &cfg.weth_address,
        token_str,
        &breakdown,
        cfg.eth_inr_rate,
    ) {
        error!("Failed to record live VDA tax log: {e}");
    }

    Ok(())
}
