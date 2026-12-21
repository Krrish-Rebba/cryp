use alloy::network::EthereumWallet;
use alloy::primitives::{Address, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::signers::local::PrivateKeySigner;
use alloy::sol;
use alloy::sol_types::SolEvent;
use anyhow::{Context, Result};
use chrono::Utc;
use shared::calldata::{try_to_sol_leg, IFlashArbExecutor};
use shared::config::SystemConfig;
use shared::ledger::VirtualLedger;
use shared::tax::{
    evaluate_inr_profitability_exact_fee_wei, reconstruct_pre_fee_output_wei, wei_to_eth,
};
use shared::types::SimulatedTrade;
use std::str::FromStr;
use tokio::sync::{mpsc, watch};
use tracing::{error, info, warn};

sol! {
    interface IFlashArbExecutorEvents {
        event ArbitrageExecuted(
            address indexed asset,
            address indexed tokenOut,
            uint256 amountBorrowed,
            uint256 feePaid,
            uint256 netProfit,
            uint256 savingsTransferred,
            uint256 operatingRetained
        );
    }
}

pub async fn run_executor(
    cfg: SystemConfig,
    mut ledger: VirtualLedger,
    mut rx: mpsc::Receiver<SimulatedTrade>,
    p_success_tx: watch::Sender<f64>,
    shutdown_tx: watch::Sender<bool>,
    latest_block_rx: watch::Receiver<u64>,
) -> Result<()> {
    let signer: PrivateKeySigner = cfg.private_key.parse().context("Invalid PRIVATE_KEY")?;
    let signer_addr = signer.address();
    let wallet = EthereumWallet::from(signer);
    let url = cfg.rpc_url.parse().context("Invalid RPC_URL")?;
    let provider = ProviderBuilder::new()
        .with_recommended_fillers()
        .wallet(wallet)
        .on_http(url);

    let executor_addr = Address::from_str(&cfg.contract_address).context("Invalid CONTRACT_ADDRESS")?;
    let executor = IFlashArbExecutor::new(executor_addr, &provider);
    let max_gas_wei = (cfg.max_gas_gwei * 1_000_000_000.0).round() as u128;
    let mut cached_nonce: Option<u64> = None;

    while let Some(trade) = rx.recv().await {
        let latest_blk = *latest_block_rx.borrow();
        if latest_blk > trade.signal.block_number.saturating_add(cfg.max_signal_age_blocks) {
            warn!(
                signal_block = trade.signal.block_number,
                latest_block = latest_blk,
                max_age = cfg.max_signal_age_blocks,
                "Executor dropped stale trade before submission"
            );
            continue;
        }

        let summary = ledger.summary()?;
        if summary.daily_reverts >= cfg.max_daily_reverts {
            error!(
                reverts = summary.daily_reverts,
                max = cfg.max_daily_reverts,
                "Circuit breaker tripped: daily revert limit reached; shutting down pipeline"
            );
            let _ = shutdown_tx.send(true);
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
            info!(
                id = %shadow_id,
                net_inr = format!("{:.2}", trade.true_net_profit_inr),
                ev_inr = format!("{:.2}", trade.expected_value_inr),
                live_net_inr = format!("{:.2}", updated.cumulative_true_net_profit_inr),
                "Paper trade recorded (isolated from live tax totals)"
            );
            continue;
        }

        let nonce = match cached_nonce {
            Some(n) => n,
            None => provider
                .get_transaction_count(signer_addr)
                .await
                .context("Failed to fetch wallet nonce")?,
        };

        let sol_leg1 = match try_to_sol_leg(trade.signal.leg1) {
            Ok(l) => l,
            Err(e) => {
                warn!("Invalid leg1 SwapLegSpec in executor: {e}");
                continue;
            }
        };
        let sol_leg2 = match try_to_sol_leg(trade.signal.leg2) {
            Ok(l) => l,
            Err(e) => {
                warn!("Invalid leg2 SwapLegSpec in executor: {e}");
                continue;
            }
        };
        let gas_limit = (trade.estimated_gas_units * 120) / 100;
        let call = executor
            .executeArbitrageMulti(
                trade.signal.pair.base_token,
                U256::from(trade.signal.candidate_loan_wei),
                sol_leg1,
                sol_leg2,
                trade.signal.pair.quote_token,
                trade.min_onchain_profit_wei,
            )
            .gas(gas_limit)
            .max_fee_per_gas(trade.gas_price_wei)
            .max_priority_fee_per_gas(trade.priority_fee_wei)
            .nonce(nonce);

        match call.send().await {
            Ok(pending) => {
                cached_nonce = Some(nonce + 1);
                let tx_hash = format!("{:#x}", pending.tx_hash());
                match pending.get_receipt().await {
                    Ok(receipt) if receipt.status() => {
                        let blk = receipt.block_number.unwrap_or(trade.signal.block_number);
                        let gas_used = receipt.gas_used as u128;
                        let eff_price = receipt.effective_gas_price;
                        let realized_gas_wei = gas_used.saturating_mul(eff_price).saturating_add(trade.l1_data_fee_wei);

                        // Parse realized netProfit & feePaid from ArbitrageExecuted event if present.
                        // Note: Solidity's netProfit is already post-fee (assetReceived - amount - feePaid),
                        // so we reconstruct pre-fee output_wei before evaluating canonical profitability
                        // to ensure flash_loan_fee is counted exactly once.
                        let mut final_amount_wei = trade.signal.expected_final_wei;
                        let mut flash_fee_paid_wei =
                            (trade.signal.candidate_loan_wei.saturating_mul(cfg.flash_loan_fee_bps)) / 10_000;
                        for log in receipt.inner.logs() {
                            if let Ok(ev) = IFlashArbExecutorEvents::ArbitrageExecuted::decode_log(&log.inner, true) {
                                let post_fee_profit_wei: u128 = ev
                                    .netProfit
                                    .try_into()
                                    .unwrap_or(final_amount_wei.saturating_sub(trade.signal.candidate_loan_wei));
                                flash_fee_paid_wei = ev.feePaid.try_into().unwrap_or(flash_fee_paid_wei);
                                final_amount_wei = reconstruct_pre_fee_output_wei(
                                    trade.signal.candidate_loan_wei,
                                    post_fee_profit_wei,
                                    flash_fee_paid_wei,
                                );
                                break;
                            }
                        }

                        let realized_eval = evaluate_inr_profitability_exact_fee_wei(
                            trade.signal.candidate_loan_wei,
                            final_amount_wei,
                            flash_fee_paid_wei,
                            true,
                            cfg.dex_fee_bps,
                            realized_gas_wei,
                            trade.eth_inr_rate,
                            cfg.min_net_profit_inr,
                        );
                        let mut realized_trade = trade.clone();
                        realized_trade.signal.expected_final_wei = final_amount_wei;
                        realized_trade.gross_gain_inr = realized_eval.gross_gain_inr;
                        realized_trade.tax_liability_inr = realized_eval.tax_liability_inr;
                        realized_trade.gas_cost_inr = realized_eval.gas_cost_inr;
                        realized_trade.flash_loan_fee_inr = realized_eval.flash_loan_fee_inr;
                        realized_trade.true_net_profit_inr = realized_eval.true_net_profit_inr;
                        realized_trade.tds_1_pct_inr = realized_eval.tds_1_pct_inr;

                        let updated = ledger.record_trade(
                            &tx_hash,
                            blk,
                            &realized_trade,
                            trade.eth_inr_rate,
                            false,
                        )?;
                        let _ = p_success_tx.send(ledger.live_fill_rate(cfg.prior_win_rate));

                        info!(
                            tx_hash = %tx_hash,
                            block = blk,
                            net_inr = format!("{:.2}", realized_trade.true_net_profit_inr),
                            cumulative_net_inr = format!("{:.2}", updated.cumulative_true_net_profit_inr),
                            "Live arbitrage confirmed"
                        );
                        if updated.cumulative_true_net_profit_inr >= cfg.scale_out_target_inr {
                            info!(
                                cumulative_net_inr = updated.cumulative_true_net_profit_inr,
                                "Phase 4 milestone reached: ready to extract principal and trade on house money"
                            );
                        }
                    }
                    Ok(receipt) => {
                        cached_nonce = None;
                        let blk = receipt.block_number.unwrap_or(trade.signal.block_number);
                        let realized_gas_wei = (receipt.gas_used as u128)
                            .saturating_mul(receipt.effective_gas_price)
                            .saturating_add(trade.l1_data_fee_wei);
                        let gas_inr = wei_to_eth(realized_gas_wei) * trade.eth_inr_rate;
                        let reverts = ledger.record_revert_with_gas(
                            &tx_hash,
                            blk,
                            &trade.signal.pair.symbol,
                            trade.signal.direction_label,
                            trade.eth_inr_rate,
                            gas_inr,
                            trade.l1_data_fee_inr,
                        )?;
                        let _ = p_success_tx.send(ledger.live_fill_rate(cfg.prior_win_rate));
                        warn!(tx_hash = %tx_hash, gas_loss_inr = format!("{gas_inr:.2}"), daily_reverts = reverts, "Transaction reverted; gas loss recorded");
                        if reverts >= cfg.max_daily_reverts {
                            let _ = shutdown_tx.send(true);
                            break;
                        }
                    }
                    Err(e) => {
                        cached_nonce = None;
                        let reverts = ledger.record_revert_with_gas(
                            &tx_hash,
                            trade.signal.block_number,
                            &trade.signal.pair.symbol,
                            trade.signal.direction_label,
                            trade.eth_inr_rate,
                            trade.gas_cost_inr,
                            trade.l1_data_fee_inr,
                        )?;
                        let _ = p_success_tx.send(ledger.live_fill_rate(cfg.prior_win_rate));
                        warn!(tx_hash = %tx_hash, daily_reverts = reverts, "Receipt fetch failed: {e}");
                    }
                }
            }
            Err(e) => {
                cached_nonce = None;
                warn!("Failed to submit transaction (no gas spent): {e}");
            }
        }
    }

    Ok(())
}
