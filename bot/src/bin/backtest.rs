use alloy::consensus::Transaction;
use alloy::eips::{BlockId, BlockNumberOrTag};
use alloy::primitives::{aliases::I24, Address, Bytes, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::rpc::types::BlockTransactionsKind;
use alloy::sol;
use anyhow::{Context, Result};
use shared::config::SystemConfig;
use shared::tax::{evaluate_inr_profitability, wei_to_eth};
use shared::types::SwapLegSpec;
use std::env;
use std::str::FromStr;
use tracing::{info, warn};

const BASE_BLOCKS_PER_DAY: u64 = 43_200; // 2s block time
const DEFAULT_L2_GAS_UNITS: u64 = 350_000;

sol! {
    #[sol(rpc)]
    interface IMulticall3Probe {
        function getBlockNumber() external view returns (uint256 blockNumber);
    }

    #[sol(rpc)]
    interface IGasPriceOracle {
        function getL1Fee(bytes memory _data) external view returns (uint256);
    }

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

fn parse_arg_u64(args: &[String], flag: &str, default: u64) -> u64 {
    args.windows(2)
        .find(|w| w[0] == flag)
        .and_then(|w| w[1].parse::<u64>().ok())
        .unwrap_or(default)
}

fn parse_arg_f64(args: &[String], flag: &str, default: f64) -> f64 {
    args.windows(2)
        .find(|w| w[0] == flag)
        .and_then(|w| w[1].parse::<f64>().ok())
        .unwrap_or(default)
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args: Vec<String> = env::args().collect();
    let days = parse_arg_u64(&args, "--days", 30);
    let samples = parse_arg_u64(&args, "--samples", 120).max(1);
    let infra_cost_inr = parse_arg_f64(&args, "--infra-cost-inr", 4000.0);
    let win_rate = parse_arg_f64(&args, "--win-rate", 0.05).clamp(0.0, 1.0);

    let cfg = SystemConfig::from_env()?;
    let url = cfg.rpc_url.parse().context("Invalid RPC_URL")?;
    let provider = ProviderBuilder::new().on_http(url);

    let multicall_addr = Address::from_str(&cfg.multicall3).context("Invalid MULTICALL3")?;
    let oracle_addr =
        Address::from_str(&cfg.gas_price_oracle).context("Invalid GAS_PRICE_ORACLE")?;
    let executor_addr =
        Address::from_str(&cfg.contract_address).context("Invalid CONTRACT_ADDRESS")?;
    let mc_probe = IMulticall3Probe::new(multicall_addr, &provider);
    let oracle = IGasPriceOracle::new(oracle_addr, &provider);
    let executor = IFlashArbExecutor::new(executor_addr, &provider);

    let head = provider
        .get_block_number()
        .await
        .context("Failed to fetch head block")?;
    info!(head, days, samples, rpc = %cfg.rpc_url, "Probing historical archive depth...");

    // Probe archive state support (head, 1d, 7d, 30d)
    let mut max_depth_blocks = 0_u64;
    for (label, offset) in [
        ("head-10", 10_u64),
        ("1d", BASE_BLOCKS_PER_DAY),
        ("7d", 7 * BASE_BLOCKS_PER_DAY),
        ("30d", 30 * BASE_BLOCKS_PER_DAY),
    ] {
        let target = head.saturating_sub(offset);
        match mc_probe
            .getBlockNumber()
            .block(BlockId::number(target))
            .call()
            .await
        {
            Ok(_) => {
                info!(window = label, block = target, "Archive state OK");
                max_depth_blocks = offset;
            }
            Err(e) => {
                warn!(
                    window = label,
                    block = target,
                    "Archive state pruned/unavailable: {e}"
                );
                break;
            }
        }
    }

    if max_depth_blocks == 0 {
        anyhow::bail!("RPC does not support historical state queries even 10 blocks back; use an archive RPC or Anvil fork.");
    }

    let requested_depth = days.saturating_mul(BASE_BLOCKS_PER_DAY);
    let actual_depth = requested_depth.min(max_depth_blocks);
    let start_block = head.saturating_sub(actual_depth);
    let step = (actual_depth / samples).max(1);

    let mut watchlist = discovery::discover_active_pairs(&cfg).await?;
    if watchlist.is_empty() {
        let weth = cfg.weth_address.parse()?;
        let router_a = cfg.router_a.parse()?;
        let router_b = cfg.router_b.parse()?;
        for (idx, t) in cfg.target_tokens.iter().enumerate() {
            watchlist.push(shared::types::WatchedPair {
                symbol: format!("CFG_PAIR_{idx}"),
                base_token: weth,
                quote_token: t.parse()?,
                router_a,
                router_b,
            });
        }
    }

    info!(
        start_block,
        end_block = head,
        step,
        pairs = watchlist.len(),
        "Starting historical replay"
    );

    let mut blocks_ok = 0_u64;
    let mut blocks_err = 0_u64;
    let mut opps_found = 0_u64;
    let mut total_gross_inr = 0.0_f64;
    let mut total_tax_inr = 0.0_f64;
    let mut total_gas_inr = 0.0_f64;
    let mut total_net_inr = 0.0_f64;
    let mut priority_fees_gwei: Vec<f64> = Vec::new();

    let mut b = start_block;
    while b <= head {
        match monitor::scan_watchlist_at_block(&provider, b, &cfg, &watchlist).await {
            Ok((_blk, best_bps, best_label, signals)) => {
                blocks_ok += 1;
                let block_info = provider
                    .get_block_by_number(BlockNumberOrTag::Number(b), BlockTransactionsKind::Full)
                    .await
                    .ok()
                    .flatten();

                let mut base_fee_wei = 10_000_000_u128; // 0.01 gwei fallback
                if let Some(ref blk) = block_info {
                    base_fee_wei = blk.header.base_fee_per_gas.unwrap_or(10_000_000) as u128;
                    if let Some(txs) = blk.transactions.as_transactions() {
                        for tx in txs {
                            let tip = tx.max_priority_fee_per_gas().unwrap_or_else(|| {
                                tx.gas_price()
                                    .unwrap_or(base_fee_wei)
                                    .saturating_sub(base_fee_wei)
                            });
                            if tip > 0 {
                                priority_fees_gwei.push((tip as f64) / 1e9_f64);
                            }
                        }
                    }
                }

                for sig in signals {
                    let call = executor.executeArbitrageMulti(
                        sig.pair.base_token,
                        U256::from(sig.candidate_loan_wei),
                        to_sol_leg(sig.leg1),
                        to_sol_leg(sig.leg2),
                        sig.pair.quote_token,
                        U256::ZERO,
                    );
                    let calldata: Bytes = call.calldata().clone();
                    let Ok(l1_res) = oracle
                        .getL1Fee(calldata)
                        .block(BlockId::number(b))
                        .call()
                        .await
                    else {
                        continue;
                    };
                    let l1_fee_wei: u128 = l1_res._0.try_into().unwrap_or(0);
                    if l1_fee_wei == 0 {
                        continue;
                    }

                    let l2_gas_wei = (DEFAULT_L2_GAS_UNITS as u128).saturating_mul(base_fee_wei);
                    let total_gas_wei = l2_gas_wei.saturating_add(l1_fee_wei);
                    let eval = evaluate_inr_profitability(
                        sig.candidate_loan_wei,
                        sig.expected_final_wei,
                        cfg.flash_loan_fee_bps,
                        true,
                        cfg.dex_fee_bps,
                        total_gas_wei,
                        cfg.eth_inr_rate,
                        cfg.min_net_profit_inr,
                    );
                    if eval.meets_target {
                        opps_found += 1;
                        total_gross_inr += eval.gross_gain_inr;
                        total_tax_inr += eval.tax_liability_inr;
                        total_gas_inr += eval.gas_cost_inr;
                        total_net_inr += eval.true_net_profit_inr;
                        info!(
                            block = b,
                            symbol = %sig.pair.symbol,
                            dir = sig.direction_label,
                            l1_inr = format!("{:.2}", wei_to_eth(l1_fee_wei) * cfg.eth_inr_rate),
                            net_inr = format!("{:.2}", eval.true_net_profit_inr),
                            "Historical opportunity"
                        );
                    }
                }

                if blocks_ok % 10 == 0 {
                    info!(
                        progress = format!("{blocks_ok}/{samples}"),
                        block = b,
                        best = %best_label,
                        best_bps = format!("{best_bps:.2}"),
                        opps_found,
                        "Backtest progress"
                    );
                }
            }
            Err(e) => {
                blocks_err += 1;
                warn!(block = b, "Block scan failed: {e}");
            }
        }
        b = b.saturating_add(step);
    }

    priority_fees_gwei.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let med_tip = if priority_fees_gwei.is_empty() {
        0.0
    } else {
        priority_fees_gwei[priority_fees_gwei.len() / 2]
    };
    let p90_tip = if priority_fees_gwei.is_empty() {
        0.0
    } else {
        priority_fees_gwei[(priority_fees_gwei.len() * 9) / 10]
    };

    let scale = step as f64;
    let est_total_opps = (opps_found as f64) * scale;
    let est_gross_inr = total_gross_inr * scale;
    let est_tax_inr = total_tax_inr * scale;
    let est_gas_inr = total_gas_inr * scale;
    let est_expected_net_inr = win_rate * (total_net_inr * scale) - (1.0 - win_rate) * est_gas_inr;

    println!("\n=== BACKTEST SUMMARY ===");
    println!(
        "Window Replayed       : blocks {start_block}..{head} (step={step}, scale={scale:.0}x)"
    );
    println!("Blocks OK / Failed    : {blocks_ok} / {blocks_err}");
    println!("Sampled Opps / Scaled : {opps_found} / {est_total_opps:.0} (assumed win_rate={win_rate:.2})");
    println!("Scaled Gross Gain INR : {est_gross_inr:.2}");
    println!("Scaled VDA Tax (31.2%): {est_tax_inr:.2}");
    println!("Scaled L2+L1 Gas INR  : {est_gas_inr:.2}");
    println!("Expected Net INR      : {est_expected_net_inr:.2} (after failed-tx gas)");
    println!("Block Priority Fees   : median={med_tip:.4} gwei, p90={p90_tip:.4} gwei");
    println!("Infra Cost INR        : {infra_cost_inr:.2}");
    println!("--- Win-Rate Sensitivity ---");
    for wr in [0.01_f64, 0.05, 0.20] {
        let ev_wr = wr * (total_net_inr * scale) - (1.0 - wr) * est_gas_inr;
        let status = if ev_wr < infra_cost_inr {
            "STOP"
        } else {
            "POSITIVE"
        };
        println!(
            "  win_rate={:>4.0}%       : Expected Net = {ev_wr:>10.2} INR  [{status}]",
            wr * 100.0
        );
    }
    if est_expected_net_inr < infra_cost_inr {
        println!("VERDICT (wr={win_rate:.2})   : STOP — Expected Net INR ({est_expected_net_inr:.2}) < Infra Cost ({infra_cost_inr:.2})");
    } else {
        println!("VERDICT (wr={win_rate:.2})   : POSITIVE — Expected Net INR ({est_expected_net_inr:.2}) >= Infra Cost ({infra_cost_inr:.2})");
    }

    Ok(())
}
