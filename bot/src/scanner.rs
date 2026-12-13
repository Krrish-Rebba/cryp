use crate::config::BotConfig;
use crate::logger::TaxLogger;
use crate::tax::evaluate_profitability;
use alloy::network::EthereumWallet;
use alloy::primitives::{Address, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::signers::local::PrivateKeySigner;
use alloy::sol;
use anyhow::{Context, Result};
use std::str::FromStr;
use tracing::{error, info, warn};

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

pub async fn run_cycle(cfg: &BotConfig, logger: &TaxLogger) -> Result<()> {
    let signer: PrivateKeySigner = cfg.private_key.parse().context("Invalid PRIVATE_KEY")?;
    let wallet = EthereumWallet::from(signer);
    let url = cfg.rpc_url.parse().context("Invalid RPC_URL")?;

    let provider = ProviderBuilder::new()
        .with_recommended_fillers()
        .wallet(wallet)
        .on_http(url);

    let router_a_addr = Address::from_str(&cfg.router_a).context("Invalid ROUTER_A")?;
    let router_b_addr = Address::from_str(&cfg.router_b).context("Invalid ROUTER_B")?;
    let weth_addr = Address::from_str(&cfg.weth_address).context("Invalid WETH_ADDRESS")?;
    let token_addr = Address::from_str(&cfg.target_token).context("Invalid TARGET_TOKEN")?;
    let arb_addr = Address::from_str(&cfg.contract_address).context("Invalid CONTRACT_ADDRESS")?;

    let router_a = IUniswapV2Router::new(router_a_addr, &provider);
    let router_b = IUniswapV2Router::new(router_b_addr, &provider);
    let arb_contract = IFlashLoanArbitrage::new(arb_addr, &provider);

    let loan_u256 = U256::from(cfg.loan_amount_wei);

    // 1. Quote Router A: WETH -> TARGET_TOKEN
    let path1 = vec![weth_addr, token_addr];
    let amounts1 = router_a
        .getAmountsOut(loan_u256, path1)
        .call()
        .await
        .context("Router A getAmountsOut failed")?
        .amounts;
    let token_out = *amounts1.get(1).context("Missing Router A output amount")?;

    // 2. Quote Router B: TARGET_TOKEN -> WETH
    let path2 = vec![token_addr, weth_addr];
    let amounts2 = router_b
        .getAmountsOut(token_out, path2)
        .call()
        .await
        .context("Router B getAmountsOut failed")?
        .amounts;
    let final_weth = *amounts2.get(1).context("Missing Router B output amount")?;

    let final_weth_u128: u128 = final_weth.try_into().unwrap_or(u128::MAX);

    // Quick pre-check before gas estimation
    if final_weth_u128 <= cfg.loan_amount_wei {
        return Ok(());
    }

    // 3. Estimate gas via RPC eth_estimateGas
    let gas_price = provider.get_gas_price().await.context("Failed to fetch gas price")?;
    let aave_fee = (cfg.loan_amount_wei * cfg.aave_fee_bps) / 10_000;
    let min_contract_profit = U256::from(aave_fee + cfg.min_post_tax_profit_wei);

    let call_builder = arb_contract.executeArbitrage(
        weth_addr,
        loan_u256,
        router_a_addr,
        router_b_addr,
        token_addr,
        min_contract_profit,
    );

    let estimated_gas = match call_builder.estimate_gas().await {
        Ok(g) => g,
        Err(e) => {
            warn!("Simulation/estimateGas reverted (skipping): {e}");
            return Ok(());
        }
    };

    let gas_cost_wei = estimated_gas as u128 * gas_price;

    // 4. Evaluate post-tax profitability (31.2% Indian VDA tax on gross gain)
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
        gross_gain_wei = breakdown.gross_swap_gain,
        aave_fee_wei = breakdown.aave_fee,
        gas_cost_wei = breakdown.gas_cost,
        india_tax_wei = breakdown.india_tax,
        post_tax_net_wei = breakdown.post_tax_net,
        "Profitable post-tax arbitrage opportunity detected"
    );

    if cfg.dry_run {
        info!("DRY_RUN=true: skipping transaction broadcast");
        return Ok(());
    }

    // 5. Submit transaction with 20% gas limit buffer
    let gas_limit = (estimated_gas * 120) / 100;
    let pending = call_builder
        .gas(gas_limit)
        .send()
        .await
        .context("Failed to submit executeArbitrage tx")?;

    let tx_hash = format!("{:#x}", pending.tx_hash());
    info!(tx_hash = %tx_hash, "Transaction submitted, waiting for confirmation");

    let receipt = pending
        .get_receipt()
        .await
        .context("Failed waiting for receipt")?;

    let block_num = receipt.block_number.unwrap_or_default();
    info!(tx_hash = %tx_hash, block = block_num, "Arbitrage confirmed");

    if let Err(e) = logger.record_trade(
        &tx_hash,
        block_num,
        &cfg.weth_address,
        &cfg.target_token,
        &breakdown,
        cfg.eth_inr_rate,
    ) {
        error!("Failed to record VDA tax log: {e}");
    }

    Ok(())
}
