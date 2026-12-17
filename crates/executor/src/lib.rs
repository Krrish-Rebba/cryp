use alloy::network::EthereumWallet;
use alloy::primitives::{aliases::I24, Address, U256};
use alloy::providers::ProviderBuilder;
use alloy::signers::local::PrivateKeySigner;
use alloy::sol;
use anyhow::{Context, Result};
use chrono::Utc;
use shared::config::SystemConfig;
use shared::ledger::VirtualLedger;
use shared::types::SimulatedTrade;
use std::str::FromStr;
use tokio::sync::{mpsc, watch};
use tracing::{error, info, warn};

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
}

pub async fn run_executor(
    cfg: SystemConfig,
    ledger: VirtualLedger,
    mut rx: mpsc::Receiver<SimulatedTrade>,
    cap_tx: watch::Sender<f64>,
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
    let max_gas_wei = (cfg.max_gas_gwei as u128) * 1_000_000_000;

    while let Some(trade) = rx.recv().await {
        let summary = ledger.summary()?;
        if summary.daily_reverts >= cfg.max_daily_reverts {
            error!(
                reverts = summary.daily_reverts,
                max = cfg.max_daily_reverts,
                "Circuit breaker tripped: daily revert limit reached; halting execution"
            );
            break;
        }

        if trade.gas_price_wei > max_gas_wei {
            warn!(
                gas_price_wei = trade.gas_price_wei,
                max_gas_wei,
                "Gas price exceeds MAX_GAS_GWEI cap; skipping trade"
            );
            continue;
        }

        if cfg.dry_run {
            let shadow_id = format!(
                "SHADOW_{}_{}",
                trade.signal.direction_label,
                Utc::now().timestamp_millis()
            );
            let updated = ledger.record_trade(
                &shadow_id,
                trade.signal.block_number,
                &trade,
                trade.eth_inr_rate,
                true,
            )?;
            let wallet_balance_inr = cfg.initial_capital_inr + updated.cumulative_true_net_profit_inr;
            let _ = cap_tx.send(wallet_balance_inr);
            info!(
                id = %shadow_id,
                net_inr = format!("{:.2}", trade.true_net_profit_inr),
                cumulative_net_inr = format!("{:.2}", updated.cumulative_true_net_profit_inr),
                wallet_balance_inr = format!("{:.2}", wallet_balance_inr),
                capital_multiplier = format!("{:.2}x", wallet_balance_inr / cfg.initial_capital_inr.max(1.0)),
                tax_reserve_inr = format!("{:.2}", updated.cumulative_tax_reserve_inr),
                milestone_inr = cfg.scale_out_target_inr,
                "Shadow/paper trade recorded"
            );
            continue;
        }

        let gas_limit = (trade.estimated_gas_units * 120) / 100;
        let sol_legs: Vec<IFlashArbExecutor::SwapLeg> = trade
            .signal
            .legs
            .iter()
            .map(|l| IFlashArbExecutor::SwapLeg {
                kind: l.kind as u8,
                router: l.router,
                factory: l.factory,
                feeOrTickSpacing: I24::try_from(l.fee_or_tick_spacing).unwrap_or_default(),
                stable: l.stable,
            })
            .collect();

        let call = executor
            .executeArbitragePath(
                trade.signal.pair.base_token,
                U256::from(trade.signal.candidate_loan_wei),
                sol_legs,
                trade.signal.path_tokens.clone(),
                trade.min_onchain_profit_wei,
            )
            .gas(gas_limit);

        match call.send().await {
            Ok(pending) => {
                let tx_hash = format!("{:#x}", pending.tx_hash());
                match pending.get_receipt().await {
                    Ok(receipt) if receipt.status() => {
                        let blk = receipt.block_number.unwrap_or(trade.signal.block_number);
                        let updated = ledger.record_trade(
                            &tx_hash,
                            blk,
                            &trade,
                            trade.eth_inr_rate,
                            false,
                        )?;
                        let wallet_balance_inr =
                            cfg.initial_capital_inr + updated.cumulative_true_net_profit_inr;
                        let _ = cap_tx.send(wallet_balance_inr);
                        info!(
                            tx_hash = %tx_hash,
                            block = blk,
                            cumulative_net_inr = format!("{:.2}", updated.cumulative_true_net_profit_inr),
                            wallet_balance_inr = format!("{:.2}", wallet_balance_inr),
                            "Live arbitrage confirmed"
                        );
                        if updated.cumulative_true_net_profit_inr >= cfg.scale_out_target_inr {
                            info!(
                                cumulative_net_inr = updated.cumulative_true_net_profit_inr,
                                "Phase 4 milestone reached: ready to extract INR 500 principal and trade on house money"
                            );
                        }
                    }
                    Ok(_) | Err(_) => {
                        let reverts = ledger.record_revert()?;
                        warn!(tx_hash = %tx_hash, daily_reverts = reverts, "Transaction reverted or receipt failed");
                    }
                }
            }
            Err(e) => {
                let reverts = ledger.record_revert()?;
                warn!(daily_reverts = reverts, "Failed to submit transaction: {e}");
            }
        }
    }

    Ok(())
}
