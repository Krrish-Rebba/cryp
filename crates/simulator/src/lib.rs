use alloy::network::EthereumWallet;
use alloy::primitives::{Address, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::signers::local::PrivateKeySigner;
use alloy::sol;
use anyhow::{Context, Result};
use shared::config::SystemConfig;
use shared::tax::evaluate_inr_profitability;
use shared::types::{ArbitrageSignal, SimulatedTrade};
use std::str::FromStr;
use tokio::sync::mpsc;
use tracing::{info, warn};

const PAPER_FALLBACK_GAS_UNITS: u64 = 350_000;

sol! {
    #[sol(rpc)]
    interface IFlashArbExecutor {
        function executeArbitrage(
            address _asset,
            uint256 _amount,
            address _routerA,
            address _routerB,
            address _tokenOut,
            uint256 _minOnChainProfit
        ) external;
    }
}

pub async fn run_simulator(
    cfg: SystemConfig,
    mut rx: mpsc::Receiver<ArbitrageSignal>,
    tx: mpsc::Sender<SimulatedTrade>,
) -> Result<()> {
    let signer: PrivateKeySigner = cfg.private_key.parse().context("Invalid PRIVATE_KEY")?;
    let wallet = EthereumWallet::from(signer);
    let url = cfg.rpc_url.parse().context("Invalid RPC_URL")?;
    let provider = ProviderBuilder::new()
        .with_recommended_fillers()
        .wallet(wallet)
        .on_http(url);

    let executor_addr = Address::from_str(&cfg.contract_address).context("Invalid CONTRACT_ADDRESS")?;
    let executor = IFlashArbExecutor::new(executor_addr, &provider);

    while let Some(signal) = rx.recv().await {
        let gas_price_wei = match provider.get_gas_price().await {
            Ok(gp) => gp,
            Err(e) => {
                warn!("Simulator failed to fetch gas price: {e}");
                continue;
            }
        };

        let flash_fee_wei = (signal.candidate_loan_wei * cfg.flash_loan_fee_bps) / 10_000;
        let min_profit_wei_approx =
            ((cfg.min_net_profit_inr / cfg.eth_inr_rate) * 1e18_f64) as u128;
        let min_onchain_profit = U256::from(flash_fee_wei + min_profit_wei_approx);

        let call = executor.executeArbitrage(
            signal.pair.base_token,
            U256::from(signal.candidate_loan_wei),
            signal.first_router,
            signal.second_router,
            signal.pair.quote_token,
            min_onchain_profit,
        );

        let estimated_gas_units = match call.estimate_gas().await {
            Ok(g) => g,
            Err(e) => {
                if cfg.dry_run {
                    PAPER_FALLBACK_GAS_UNITS
                } else {
                    warn!(
                        block = signal.block_number,
                        dir = signal.direction_label,
                        "Simulator eth_estimateGas reverted: {e}"
                    );
                    continue;
                }
            }
        };

        let gas_cost_wei = estimated_gas_units as u128 * gas_price_wei;
        let eval = evaluate_inr_profitability(
            signal.candidate_loan_wei,
            signal.expected_final_wei,
            cfg.flash_loan_fee_bps,
            true,
            cfg.dex_fee_bps,
            gas_cost_wei,
            cfg.eth_inr_rate,
            cfg.min_net_profit_inr,
        );

        if !eval.meets_target {
            continue;
        }

        info!(
            block = signal.block_number,
            symbol = %signal.pair.symbol,
            dir = signal.direction_label,
            gross_inr = format!("{:.2}", eval.gross_gain_inr),
            tax_inr = format!("{:.2}", eval.tax_liability_inr),
            gas_inr = format!("{:.2}", eval.gas_cost_inr),
            net_inr = format!("{:.2}", eval.true_net_profit_inr),
            "Simulator approved trade (>= INR {:.2} post-tax)",
            cfg.min_net_profit_inr
        );

        let sim = SimulatedTrade {
            signal,
            estimated_gas_units,
            gas_price_wei,
            min_onchain_profit_wei: min_onchain_profit,
            gross_gain_inr: eval.gross_gain_inr,
            tax_liability_inr: eval.tax_liability_inr,
            gas_cost_inr: eval.gas_cost_inr,
            dex_fees_inr: eval.dex_fees_inr,
            flash_loan_fee_inr: eval.flash_loan_fee_inr,
            true_net_profit_inr: eval.true_net_profit_inr,
            tds_1_pct_inr: eval.tds_1_pct_inr,
        };

        if tx.send(sim).await.is_err() {
            break;
        }
    }

    Ok(())
}
