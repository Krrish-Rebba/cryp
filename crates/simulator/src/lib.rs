use alloy::network::EthereumWallet;
use alloy::primitives::{aliases::I24, Address, Bytes, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::signers::local::PrivateKeySigner;
use alloy::sol;
use anyhow::{Context, Result};
use shared::config::SystemConfig;
use shared::tax::{evaluate_inr_profitability, wei_to_eth};
use shared::types::{
    ArbitrageSignal, PipelineTelemetryEvent, SimulatedTrade, SwapLegSpec, TelemetryCounters,
};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

const PAPER_L2_GAS_UNITS: u64 = 350_000;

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

        function executeArbitrageMulti(
            address _asset,
            uint256 _amount,
            SwapLeg calldata _leg1,
            SwapLeg calldata _leg2,
            address _tokenOut,
            uint256 _minOnChainProfit
        ) external;
    }

    #[sol(rpc)]
    interface IGasPriceOracle {
        function getL1Fee(bytes memory _data) external view returns (uint256);
    }

    #[sol(rpc)]
    interface IAggregatorV3 {
        function latestRoundData()
            external
            view
            returns (
                uint80 roundId,
                int256 answer,
                uint256 startedAt,
                uint256 updatedAt,
                uint80 answeredInRound
            );
    }
}

fn to_sol_leg(leg: SwapLegSpec) -> IFlashArbExecutor::SwapLeg {
    IFlashArbExecutor::SwapLeg {
        kind: leg.kind as u8,
        router: leg.router,
        factory: leg.factory,
        feeOrTickSpacing: I24::try_from(leg.fee_or_tick_spacing).unwrap_or_default(),
        stable: leg.stable,
    }
}

pub fn compute_expected_value_inr(p_success: f64, net_profit_inr: f64, failed_tx_gas_inr: f64) -> f64 {
    p_success * net_profit_inr - (1.0 - p_success) * failed_tx_gas_inr
}

pub fn compute_priority_fee_wei(
    expected_gain_wei: u128,
    gas_units: u64,
    max_gas_wei: u128,
) -> u128 {
    if gas_units == 0 || expected_gain_wei == 0 {
        return 0;
    }
    // Bid up to 10% of expected gross gain as priority fee, capped at half of max_gas_wei
    let tip_budget = expected_gain_wei / 10;
    let per_gas = tip_budget / (gas_units as u128);
    per_gas.min(max_gas_wei / 2)
}

fn emit_telemetry(
    sink: Option<&(mpsc::Sender<PipelineTelemetryEvent>, Arc<TelemetryCounters>)>,
    ev: PipelineTelemetryEvent,
) {
    if let Some((tx, counters)) = sink {
        counters.record_attempt();
        match tx.try_send(ev) {
            Ok(()) => counters.record_delivered(),
            Err(_) => counters.record_dropped(),
        }
    }
}

pub async fn run_simulator(
    cfg: SystemConfig,
    mut rx: mpsc::Receiver<ArbitrageSignal>,
    tx: mpsc::Sender<SimulatedTrade>,
    p_success_rx: watch::Receiver<f64>,
    latest_block_rx: watch::Receiver<u64>,
    telemetry: Option<(mpsc::Sender<PipelineTelemetryEvent>, Arc<TelemetryCounters>)>,
) -> Result<()> {
    let signer: PrivateKeySigner = cfg.private_key.parse().context("Invalid PRIVATE_KEY")?;
    let wallet = EthereumWallet::from(signer);
    let url = cfg.rpc_url.parse().context("Invalid RPC_URL")?;
    let provider = ProviderBuilder::new()
        .with_recommended_fillers()
        .wallet(wallet)
        .on_http(url);

    let executor_addr = Address::from_str(&cfg.contract_address).context("Invalid CONTRACT_ADDRESS")?;
    let oracle_addr = Address::from_str(&cfg.gas_price_oracle).context("Invalid GAS_PRICE_ORACLE")?;
    let executor = IFlashArbExecutor::new(executor_addr, &provider);
    let oracle = IGasPriceOracle::new(oracle_addr, &provider);
    let chainlink_feed = cfg
        .chainlink_eth_usd
        .as_deref()
        .and_then(|s| Address::from_str(s).ok())
        .map(|a| IAggregatorV3::new(a, &provider));

    let has_deployed_contract = provider
        .get_code_at(executor_addr)
        .await
        .map(|c| !c.is_empty())
        .unwrap_or(false);

    if !has_deployed_contract {
        if !cfg.dry_run {
            anyhow::bail!("CONTRACT_ADDRESS {executor_addr} has no deployed bytecode for live execution");
        }
        warn!(
            contract = %executor_addr,
            "CONTRACT_ADDRESS has no on-chain bytecode; dry-run using deterministic 350k L2 gas + real Base L1 GasPriceOracle"
        );
    }

    let max_gas_wei = (cfg.max_gas_gwei * 1_000_000_000.0).round() as u128;
    let mut cached_block_gas: (u64, u128) = (0, 0);
    let mut cached_eth_inr: (u64, f64) = (0, cfg.eth_inr_rate);

    while let Some(signal) = rx.recv().await {
        let sim_started = Instant::now();
        let signal_queue_wait_us = sim_started
            .saturating_duration_since(signal.detected_at)
            .as_micros() as u64;
        let latest_blk = *latest_block_rx.borrow();
        if latest_blk > signal.block_number.saturating_add(cfg.max_signal_age_blocks) {
            warn!(
                signal_block = signal.block_number,
                latest_block = latest_blk,
                max_age = cfg.max_signal_age_blocks,
                "Simulator dropped stale signal"
            );
            emit_telemetry(telemetry.as_ref(), PipelineTelemetryEvent::SignalStale {
                block_number: signal.block_number,
                latest_block: latest_blk,
                reason: "STALE_BLOCK_AGE",
            });
            continue;
        }

        let gas_price_wei = if cached_block_gas.0 == signal.block_number && cached_block_gas.1 > 0 {
            cached_block_gas.1
        } else {
            match provider.get_gas_price().await {
                Ok(gp) => {
                    cached_block_gas = (signal.block_number, gp);
                    gp
                }
                Err(e) => {
                    warn!("Simulator failed to fetch gas price: {e}");
                    emit_telemetry(telemetry.as_ref(), PipelineTelemetryEvent::SignalSimFailed {
                        block_number: signal.block_number,
                        symbol: signal.pair.symbol.clone(),
                        reason: "GAS_PRICE_RPC_ERROR",
                    });
                    continue;
                }
            }
        };

        if let Some(feed) = &chainlink_feed {
            if cached_eth_inr.0 == 0 || signal.block_number >= cached_eth_inr.0 + 50 {
                match feed.latestRoundData().call().await {
                    Ok(round) => {
                        let raw: i128 = round.answer.try_into().unwrap_or(0);
                        let updated_at: u64 = round.updatedAt.try_into().unwrap_or(0);
                        let mut ref_secs = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        let mut is_fresh = updated_at > 0 && ref_secs.saturating_sub(updated_at) <= 3600;
                        // Fallback for pinned historical Anvil forks: compare against chain latest block timestamp
                        if !is_fresh && updated_at > 0 {
                            if let Ok(Some(blk)) = provider
                                .get_block_by_number(
                                    alloy::eips::BlockNumberOrTag::Latest,
                                    alloy::rpc::types::BlockTransactionsKind::Hashes,
                                )
                                .await
                            {
                                ref_secs = blk.header.timestamp;
                                is_fresh = ref_secs.saturating_sub(updated_at) <= 3600;
                            }
                        }
                        if raw > 0 && is_fresh {
                            let eth_usd = (raw as f64) / 1e8_f64;
                            cached_eth_inr = (signal.block_number, eth_usd * cfg.usd_inr_rate);
                        } else {
                            warn!(raw, updated_at, ref_secs, "Chainlink ETH/USD stale or invalid; skipping");
                            emit_telemetry(telemetry.as_ref(), PipelineTelemetryEvent::SignalSimFailed {
                                block_number: signal.block_number,
                                symbol: signal.pair.symbol.clone(),
                                reason: "CHAINLINK_STALE_OR_INVALID",
                            });
                            continue;
                        }
                    }
                    Err(e) => {
                        if cached_eth_inr.0 == 0 || signal.block_number >= cached_eth_inr.0 + 500 {
                            warn!("Chainlink ETH/USD read failed and cache expired/missing: {e}");
                            emit_telemetry(telemetry.as_ref(), PipelineTelemetryEvent::SignalSimFailed {
                                block_number: signal.block_number,
                                symbol: signal.pair.symbol.clone(),
                                reason: "CHAINLINK_RPC_ERROR",
                            });
                            continue;
                        }
                    }
                }
            }
        }
        let eth_inr_rate = cached_eth_inr.1;

        let flash_fee_wei = (signal.candidate_loan_wei * cfg.flash_loan_fee_bps) / 10_000;
        let min_profit_wei_approx =
            ((cfg.min_net_profit_inr / eth_inr_rate) * 1e18_f64) as u128;
        let min_onchain_profit = U256::from(flash_fee_wei + min_profit_wei_approx);

        let call = executor.executeArbitrageMulti(
            signal.pair.base_token,
            U256::from(signal.candidate_loan_wei),
            to_sol_leg(signal.leg1),
            to_sol_leg(signal.leg2),
            signal.pair.quote_token,
            min_onchain_profit,
        );
        let calldata_bytes: Bytes = call.calldata().clone();

        // Honest simulation: if contract is deployed, eth_estimateGas MUST succeed even in dry_run
        let estimated_gas_units = if has_deployed_contract {
            match call.estimate_gas().await {
                Ok(g) => g,
                Err(e) => {
                    warn!(
                        block = signal.block_number,
                        dir = signal.direction_label,
                        "Simulator eth_estimateGas reverted (rejected): {e}"
                    );
                    emit_telemetry(telemetry.as_ref(), PipelineTelemetryEvent::SignalSimFailed {
                        block_number: signal.block_number,
                        symbol: signal.pair.symbol.clone(),
                        reason: "ESTIMATE_GAS_REVERTED",
                    });
                    continue;
                }
            }
        } else {
            PAPER_L2_GAS_UNITS
        };

        // Read real Base OP-Stack L1 data fee from GasPriceOracle predeploy; reject on failure (no silent 0)
        let l1_data_fee_wei: u128 = match oracle.getL1Fee(calldata_bytes).call().await {
            Ok(r) => match r._0.try_into() {
                Ok(v) => v,
                Err(_) => {
                    warn!("GasPriceOracle getL1Fee overflowed u128; skipping trade");
                    emit_telemetry(telemetry.as_ref(), PipelineTelemetryEvent::SignalSimFailed {
                        block_number: signal.block_number,
                        symbol: signal.pair.symbol.clone(),
                        reason: "L1_ORACLE_OVERFLOW",
                    });
                    continue;
                }
            },
            Err(e) => {
                warn!(block = signal.block_number, "GasPriceOracle getL1Fee failed (no silent zero): {e}");
                emit_telemetry(telemetry.as_ref(), PipelineTelemetryEvent::SignalSimFailed {
                    block_number: signal.block_number,
                    symbol: signal.pair.symbol.clone(),
                    reason: "L1_ORACLE_RPC_ERROR",
                });
                continue;
            }
        };

        let expected_gain_wei = signal.expected_final_wei.saturating_sub(signal.candidate_loan_wei);
        let priority_fee_wei = compute_priority_fee_wei(expected_gain_wei, estimated_gas_units, max_gas_wei);
        let effective_gas_price_wei = gas_price_wei.saturating_add(priority_fee_wei);

        let l2_gas_cost_wei = (estimated_gas_units as u128).saturating_mul(effective_gas_price_wei);
        let total_gas_cost_wei = l2_gas_cost_wei.saturating_add(l1_data_fee_wei);
        let l1_data_fee_inr = wei_to_eth(l1_data_fee_wei) * eth_inr_rate;

        let eval = evaluate_inr_profitability(
            signal.candidate_loan_wei,
            signal.expected_final_wei,
            cfg.flash_loan_fee_bps,
            true,
            cfg.dex_fee_bps,
            total_gas_cost_wei,
            eth_inr_rate,
            cfg.min_net_profit_inr,
        );

        let p_success = *p_success_rx.borrow();
        let expected_value_inr = compute_expected_value_inr(
            p_success,
            eval.true_net_profit_inr,
            eval.gas_cost_inr,
        );

        let sim_us = sim_started.elapsed().as_micros() as u64;
        let total_header_to_sim_us = signal
            .ingest_to_candidate_us
            .map(|ingest| ingest.saturating_add(signal_queue_wait_us).saturating_add(sim_us));
        let approved = eval.meets_target && expected_value_inr > 0.0;

        emit_telemetry(telemetry.as_ref(), PipelineTelemetryEvent::SignalSimulated {
            block_number: signal.block_number,
            symbol: signal.pair.symbol.clone(),
            approved,
            net_inr: eval.true_net_profit_inr,
            ev_inr: expected_value_inr,
            ingest_to_candidate_us: signal.ingest_to_candidate_us,
            signal_queue_wait_us,
            sim_us,
            total_header_to_sim_us,
        });

        if !approved {
            continue;
        }

        info!(
            block = signal.block_number,
            symbol = %signal.pair.symbol,
            dir = signal.direction_label,
            eth_inr = format!("{eth_inr_rate:.0}"),
            gross_inr = format!("{:.2}", eval.gross_gain_inr),
            tax_inr = format!("{:.2}", eval.tax_liability_inr),
            l1_inr = format!("{l1_data_fee_inr:.2}"),
            gas_inr = format!("{:.2}", eval.gas_cost_inr),
            net_inr = format!("{:.2}", eval.true_net_profit_inr),
            ev_inr = format!("{expected_value_inr:.2}"),
            p_ok = format!("{p_success:.2}"),
            ingest_us = ?signal.ingest_to_candidate_us,
            queue_us = signal_queue_wait_us,
            sim_us,
            total_us = ?total_header_to_sim_us,
            "Simulator approved trade"
        );

        let sim = SimulatedTrade {
            signal,
            estimated_gas_units,
            gas_price_wei: effective_gas_price_wei,
            priority_fee_wei,
            l1_data_fee_wei,
            min_onchain_profit_wei: min_onchain_profit,
            eth_inr_rate,
            gross_gain_inr: eval.gross_gain_inr,
            tax_liability_inr: eval.tax_liability_inr,
            gas_cost_inr: eval.gas_cost_inr,
            l1_data_fee_inr,
            dex_fees_inr: eval.dex_fees_inr,
            flash_loan_fee_inr: eval.flash_loan_fee_inr,
            true_net_profit_inr: eval.true_net_profit_inr,
            expected_value_inr,
            tds_1_pct_inr: eval.tds_1_pct_inr,
        };

        if tx.send(sim).await.is_err() {
            break;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_expected_value_and_priority_fee() {
        // 70% win rate: 0.7 * 10 - 0.3 * 1 = 6.7 INR > 0
        let ev_good = compute_expected_value_inr(0.70, 10.0, 1.0);
        assert!((ev_good - 6.7).abs() < 1e-9);

        // 50% win rate with 1 INR gain and 2 INR revert gas: 0.5 * 1 - 0.5 * 2 = -0.5 < 0
        let ev_bad = compute_expected_value_inr(0.50, 1.0, 2.0);
        assert!(ev_bad < 0.0);

        // Priority fee is 10% of expected gain / gas_units, capped at max_gas_wei / 2
        let tip = compute_priority_fee_wei(10_000_000_000_000_000, 350_000, 500_000_000);
        assert_eq!(tip, 250_000_000);
    }

    #[test]
    fn test_simulator_threshold_boundaries_and_phase_0_6_6_replay() {
        let loan_wei: u128 = 10_000_000_000_000_000; // 0.01 ETH
        let total_gas_wei: u128 = 350_000 * 5_000_000 + 100_000_000_000; // 350k * 0.005 gwei + 1e11 L1

        // 1. Threshold boundary checks at both ETH=300k INR and live-like ETH=123k INR
        for eth_inr in [300_000.0_f64, 123_000.0_f64] {
            let min_gross_for_1_inr =
                ((1.0_f64 / shared::tax::POST_TAX_RETENTION) / eth_inr * 1e18_f64).ceil() as u128;
            let exact_threshold_gross = total_gas_wei + min_gross_for_1_inr;

            // Just below threshold -> rejected
            let below = shared::tax::evaluate_inr_profitability(
                loan_wei,
                loan_wei + exact_threshold_gross - 1_000_000_000_000,
                0,
                true,
                60,
                total_gas_wei,
                eth_inr,
                1.0,
            );
            assert!(!below.meets_target);
            assert_eq!(below.dex_fees_inr, 0.0); // dex_fees_included_in_quote=true

            // Just above threshold -> approved
            let above = shared::tax::evaluate_inr_profitability(
                loan_wei,
                loan_wei + exact_threshold_gross + 1_000_000_000_000,
                0,
                true,
                60,
                total_gas_wei,
                eth_inr,
                1.0,
            );
            assert!(above.meets_target);
            assert!(above.true_net_profit_inr >= 1.0);
        }

        // 2. Replay all 8 distinct gross_wei values from the 28 Phase 0.6.6 CFG_0 rejections
        let phase_0_6_6_gross_samples: [u128; 8] = [
            2_686_938_524,
            13_847_819_015,
            25_472_298_769,
            85_367_499_972,
            284_907_268_484,
            463_834_676_377,
            524_452_151_606,
            735_042_753_885,
        ];
        for gross_wei in phase_0_6_6_gross_samples {
            for eth_inr in [300_000.0_f64, 123_000.0_f64] {
                let eval = shared::tax::evaluate_inr_profitability(
                    loan_wei,
                    loan_wei + gross_wei,
                    0,
                    true,
                    60,
                    total_gas_wei,
                    eth_inr,
                    1.0,
                );
                assert!(!eval.meets_target);
                assert!(eval.true_net_profit_inr < 0.0);
            }
        }
    }
}
