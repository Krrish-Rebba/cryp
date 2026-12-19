use alloy::network::EthereumWallet;
use alloy::primitives::{aliases::I24, Address, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::signers::local::PrivateKeySigner;
use alloy::sol;
use anyhow::{Context, Result};
use shared::config::SystemConfig;
use shared::tax::evaluate_inr_profitability_for_asset;
use shared::types::{ArbitrageSignal, SimulatedTrade, SwapLegSpec};
use std::str::FromStr;
use tokio::sync::mpsc;
use tracing::{info, warn};

const PAPER_FALLBACK_GAS_UNITS: u64 = 350_000;

sol! {
    #[sol(rpc)]
    interface IFlashArbExecutor {
        struct SwapLeg {
            uint8 kind;
            address router;
            address factory;
            int24 feeOrTickSpacing;
            bool stable;
        }

        function executeArbitragePath(
            address _asset,
            uint256 _amount,
            SwapLeg[] calldata _legs,
            address[] calldata _pathTokens,
            uint256 _minOnChainProfit
        ) external;
    }

    #[sol(rpc)]
    interface IAggregatorV3 {
        function latestRoundData()
            external
            view
            returns (uint80 roundId, int256 answer, uint256 startedAt, uint256 updatedAt, uint80 answeredInRound);
    }
}

fn to_sol_legs(legs: &[SwapLegSpec]) -> Vec<IFlashArbExecutor::SwapLeg> {
    legs.iter()
        .map(|l| IFlashArbExecutor::SwapLeg {
            kind: l.kind as u8,
            router: l.router,
            factory: l.factory,
            feeOrTickSpacing: I24::try_from(l.fee_or_tick_spacing).unwrap_or_default(),
            stable: l.stable,
        })
        .collect()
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
    let chainlink_feed = cfg
        .chainlink_eth_usd
        .as_deref()
        .and_then(|s| Address::from_str(s).ok())
        .map(|addr| IAggregatorV3::new(addr, &provider));

    let mut cached_block_gas: Option<(u64, u128)> = None;
    let mut cached_eth_inr: (u64, f64) = (0, cfg.eth_inr_rate);

    while let Some(signal) = rx.recv().await {
        // Cache gas_price per block to avoid redundant RPC calls
        let gas_price_wei = match cached_block_gas {
            Some((blk, gp)) if blk == signal.block_number => gp,
            _ => match provider.get_gas_price().await {
                Ok(gp) => {
                    cached_block_gas = Some((signal.block_number, gp));
                    gp
                }
                Err(e) => {
                    warn!("Simulator failed to fetch gas price: {e}");
                    continue;
                }
            },
        };

        // Refresh live ETH/INR from Chainlink ETH/USD every 50 blocks
        if let Some(feed) = &chainlink_feed {
            if cached_eth_inr.0 == 0 || signal.block_number >= cached_eth_inr.0 + 50 {
                if let Ok(round) = feed.latestRoundData().call().await {
                    let raw: i128 = round.answer.try_into().unwrap_or(0);
                    if raw > 0 {
                        let eth_usd = (raw as f64) / 1e8_f64;
                        cached_eth_inr = (signal.block_number, eth_usd * cfg.usd_inr_rate);
                    }
                }
            }
        }
        let eth_inr_rate = cached_eth_inr.1;

        let loan_asset = signal
            .path_tokens
            .first()
            .copied()
            .unwrap_or(signal.pair.base_token);
        let loan_asset_inr_rate = if signal.loan_decimals == 6 {
            cfg.usd_inr_rate
        } else {
            eth_inr_rate
        };
        let scale = 10_f64.powi(signal.loan_decimals as i32);

        let flash_fee_wei = (signal.candidate_loan_wei * cfg.flash_loan_fee_bps) / 10_000;
        let min_profit_wei_approx =
            ((cfg.min_net_profit_inr / loan_asset_inr_rate) * scale) as u128;
        let min_onchain_profit = U256::from(flash_fee_wei + min_profit_wei_approx);

        let sol_legs = to_sol_legs(&signal.legs);
        let call = executor.executeArbitragePath(
            loan_asset,
            U256::from(signal.candidate_loan_wei),
            sol_legs,
            signal.path_tokens.clone(),
            min_onchain_profit,
        );

        let estimated_gas_units = if cfg.dry_run {
            PAPER_FALLBACK_GAS_UNITS
        } else {
            match call.estimate_gas().await {
                Ok(g) => g,
                Err(e) => {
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
        let eval = evaluate_inr_profitability_for_asset(
            signal.candidate_loan_wei,
            signal.expected_final_wei,
            signal.loan_decimals,
            loan_asset_inr_rate,
            cfg.flash_loan_fee_bps,
            true,
            cfg.dex_fee_bps,
            gas_cost_wei,
            eth_inr_rate,
            cfg.min_net_profit_inr,
        );

        if !eval.meets_target {
            if eval.true_net_profit_inr > 0.0 {
                info!(
                    block = signal.block_number,
                    symbol = %signal.pair.symbol,
                    dir = signal.direction_label,
                    net_inr = format!("{:.2}", eval.true_net_profit_inr),
                    min_inr = cfg.min_net_profit_inr,
                    "Simulator skipped positive trade below MIN_NET_PROFIT_INR"
                );
            }
            continue;
        }

        let spread_bps = ((signal.expected_final_wei as f64 - signal.candidate_loan_wei as f64)
            / signal.candidate_loan_wei as f64)
            * 10_000.0;
        if cfg.min_spread_bps > 0.0 && spread_bps < cfg.min_spread_bps {
            continue;
        }
        let net_per_10k_turnover = if eval.acquisition_cost_inr > 0.0 {
            (eval.true_net_profit_inr / eval.acquisition_cost_inr) * 10_000.0
        } else {
            0.0
        };
        if cfg.min_net_inr_per_10k_turnover > 0.0
            && net_per_10k_turnover < cfg.min_net_inr_per_10k_turnover
        {
            continue;
        }

        info!(
            block = signal.block_number,
            symbol = %signal.pair.symbol,
            dir = signal.direction_label,
            eth_inr = format!("{eth_inr_rate:.0}"),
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
            eth_inr_rate,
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
