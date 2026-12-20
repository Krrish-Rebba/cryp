use alloy::consensus::Transaction;
use alloy::eips::{BlockId, BlockNumberOrTag};
use alloy::primitives::{Address, Bytes, B256, I256, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::rpc::types::{BlockTransactionsKind, Filter};
use alloy::sol;
use alloy::sol_types::SolEvent;
use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::str::FromStr;
use tracing::{info, warn};

const AAVE_V3_POOL_BASE: &str = "0xA238Dd80C259a72e81d7e4664a9801593F98d1c5";
const AAVE_V3_DATA_PROVIDER_BASE: &str = "0x2d8A3C5677189723C4cB8873CfC9c8976FDF38AC";
const BALANCER_V2_VAULT_BASE: &str = "0xBA12222222228d8Ba445958a75a0704d566BF2C8";
const BASE_GAS_PRICE_ORACLE: &str = "0x420000000000000000000000000000000000000F";
const LOG_CHUNK_BLOCKS: u64 = 100;

sol! {
    #[sol(rpc)]
    interface IAaveProtocolDataProvider {
        function getReserveConfigurationData(address asset)
            external
            view
            returns (
                uint256 decimals,
                uint256 ltv,
                uint256 liquidationThreshold,
                uint256 liquidationBonus,
                uint256 reserveFactor,
                bool usageAsCollateralEnabled,
                bool borrowingEnabled,
                bool stableBorrowRateEnabled,
                bool isActive,
                bool isFrozen
            );
    }

    #[sol(rpc)]
    interface IGasPriceOracle {
        function getL1Fee(bytes memory _data) external view returns (uint256);
    }

    interface IAaveV3Pool {
        event LiquidationCall(
            address indexed collateralAsset,
            address indexed debtAsset,
            address indexed user,
            uint256 debtToCover,
            uint256 liquidatedCollateralAmount,
            address liquidator,
            bool receiveAToken
        );
    }

    interface IBalancerV2Vault {
        event FlashLoan(
            address indexed recipient,
            address indexed token,
            uint256 amount,
            uint256 feeAmount
        );
    }

    // Canonical Uniswap V2 & Aerodrome V2 Swap event
    interface IUniswapV2Pair {
        event Swap(
            address indexed sender,
            uint256 amount0In,
            uint256 amount1In,
            uint256 amount0Out,
            uint256 amount1Out,
            address indexed to
        );
    }

    // Canonical Uniswap V3 & Aerodrome Slipstream CLPool Swap event
    interface IUniswapV3Pool {
        event Swap(
            address indexed sender,
            address indexed recipient,
            int256 amount0,
            int256 amount1,
            uint160 sqrtPriceX96,
            uint128 liquidity,
            int24 tick
        );
    }

    interface IERC20Events {
        event Transfer(address indexed from, address indexed to, uint256 value);
    }

    interface IWETH9Events {
        event Deposit(address indexed dst, uint256 wad);
        event Withdrawal(address indexed src, uint256 wad);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OutcomeClassification {
    PositiveSingleTokenDeltaOnly,
    MixedTokenDeltasObserved,
    LiquidationEventsObserved,
    UnobservableOrZeroDelta,
    Reverted,
}

impl OutcomeClassification {
    fn as_str(&self) -> &'static str {
        match self {
            OutcomeClassification::PositiveSingleTokenDeltaOnly => {
                "POSITIVE_SINGLE_TOKEN_DELTA_ONLY"
            }
            OutcomeClassification::MixedTokenDeltasObserved => "MIXED_TOKEN_DELTAS_OBSERVED",
            OutcomeClassification::LiquidationEventsObserved => "LIQUIDATION_EVENTS_OBSERVED",
            OutcomeClassification::UnobservableOrZeroDelta => "UNOBSERVABLE_OR_ZERO_DELTA",
            OutcomeClassification::Reverted => "REVERTED",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FeeMetrics {
    l2_fee_wei: Option<u128>,
    base_fee_wei: Option<u128>,
    priority_fee_wei: Option<u128>,
}

fn compute_fee_metrics(
    gas_used: Option<u128>,
    effective_gas_price: Option<u128>,
    base_fee_per_gas: Option<u64>,
) -> FeeMetrics {
    let l2_fee_wei = match (gas_used, effective_gas_price) {
        (Some(g), Some(p)) if g > 0 => Some(g.saturating_mul(p)),
        _ => None,
    };
    let base_fee_wei = base_fee_per_gas.map(|b| b as u128);
    let priority_fee_wei = match (effective_gas_price, base_fee_wei) {
        (Some(eff), Some(bf)) if eff >= bf => Some(eff - bf),
        _ => None,
    };
    FeeMetrics {
        l2_fee_wei,
        base_fee_wei,
        priority_fee_wei,
    }
}

fn parse_arg_str(args: &[String], flag: &str) -> Option<String> {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map(|w| w[1].clone())
}

fn parse_arg_u64(args: &[String], flag: &str) -> Option<u64> {
    parse_arg_str(args, flag).and_then(|s| s.parse::<u64>().ok())
}

fn init_db(db_path: &str) -> Result<Connection> {
    let conn = Connection::open(db_path)?;
    conn.execute(
        "CREATE TABLE IF NOT EXISTS collection_runs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            started_utc TEXT NOT NULL,
            from_block INTEGER NOT NULL,
            to_block INTEGER NOT NULL,
            incomplete_ranges TEXT NOT NULL,
            rpc_errors INTEGER NOT NULL,
            skipped_txs INTEGER NOT NULL
        )",
        [],
    )?;
    conn.execute(
        "CREATE TABLE IF NOT EXISTS mev_transactions (
            tx_hash TEXT PRIMARY KEY,
            block_number INTEGER NOT NULL,
            tx_index INTEGER NOT NULL,
            sender TEXT NOT NULL,
            to_addr TEXT NOT NULL,
            category TEXT NOT NULL,
            success INTEGER NOT NULL,
            gas_used INTEGER NOT NULL,
            effective_gas_price_wei TEXT NOT NULL,
            base_fee_wei TEXT NOT NULL,
            priority_fee_wei TEXT NOT NULL,
            reconstructed_l2_fee_wei TEXT NOT NULL,
            reconstructed_l1_fee_wei TEXT NOT NULL,
            observed_protocol_events TEXT NOT NULL,
            observed_token_deltas TEXT NOT NULL,
            reconstructed_gross_pnl_status TEXT NOT NULL,
            estimated_net_pnl_status TEXT NOT NULL,
            outcome_classification TEXT NOT NULL
        )",
        [],
    )?;
    conn.execute(
        "CREATE TABLE IF NOT EXISTS aave_liquidations (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            tx_hash TEXT NOT NULL,
            block_number INTEGER NOT NULL,
            collateral_asset TEXT NOT NULL,
            debt_asset TEXT NOT NULL,
            debt_to_cover TEXT NOT NULL,
            liquidated_collateral TEXT NOT NULL,
            historical_liquidation_bonus_bps INTEGER,
            latest_fallback_bonus_bps INTEGER,
            reserve_params_block INTEGER,
            reserve_params_status TEXT NOT NULL,
            liquidator TEXT NOT NULL,
            receive_atoken INTEGER NOT NULL,
            UNIQUE(tx_hash, collateral_asset, debt_asset, liquidator)
        )",
        [],
    )?;
    Ok(conn)
}

fn classify_outcome(
    success: bool,
    token_deltas: &HashMap<Address, I256>,
    has_liquidation: bool,
) -> OutcomeClassification {
    if !success {
        return OutcomeClassification::Reverted;
    }
    if has_liquidation {
        return OutcomeClassification::LiquidationEventsObserved;
    }
    let nonzero: Vec<(&Address, &I256)> = token_deltas.iter().filter(|(_, v)| !v.is_zero()).collect();
    if nonzero.len() == 1 && *nonzero[0].1 > I256::ZERO {
        return OutcomeClassification::PositiveSingleTokenDeltaOnly;
    }
    if !nonzero.is_empty() {
        return OutcomeClassification::MixedTokenDeltasObserved;
    }
    OutcomeClassification::UnobservableOrZeroDelta
}

fn compute_percentiles(sorted: &[f64]) -> (f64, f64, f64, f64) {
    if sorted.is_empty() {
        return (0.0, 0.0, 0.0, 0.0);
    }
    let min = sorted[0];
    let med = sorted[sorted.len() / 2];
    let p90 = sorted[(sorted.len() * 9) / 10];
    let max = sorted[sorted.len() - 1];
    (min, med, p90, max)
}

fn accumulate_transfer_deltas(
    deltas: &mut HashMap<Address, I256>,
    tracked_entities: &HashSet<Address>,
    token: Address,
    from: Address,
    to: Address,
    value: U256,
) {
    let Ok(val_i256) = I256::try_from(value) else {
        return;
    };
    let from_tracked = tracked_entities.contains(&from);
    let to_tracked = tracked_entities.contains(&to);
    if from_tracked && !to_tracked {
        let entry = deltas.entry(token).or_insert(I256::ZERO);
        *entry = entry.saturating_sub(val_i256);
    } else if to_tracked && !from_tracked {
        let entry = deltas.entry(token).or_insert(I256::ZERO);
        *entry = entry.saturating_add(val_i256);
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    dotenvy::dotenv().ok();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args: Vec<String> = env::args().collect();
    let rpc_url = parse_arg_str(&args, "--rpc-url")
        .or_else(|| env::var("RPC_URL").ok().filter(|s| !s.trim().is_empty()))
        .unwrap_or_else(|| "https://mainnet.base.org".to_string());
    let blocks_window = parse_arg_u64(&args, "--blocks").unwrap_or(500);
    let out_db = parse_arg_str(&args, "--out-db").unwrap_or_else(|| "mev_evidence.db".to_string());
    let out_csv = parse_arg_str(&args, "--out-csv").unwrap_or_else(|| "mev_evidence.csv".to_string());

    let url = rpc_url.parse().context("Invalid RPC URL")?;
    let provider = ProviderBuilder::new().on_http(url);

    let head = provider.get_block_number().await.context("Failed to fetch head block")?;
    let to_block = parse_arg_u64(&args, "--to-block").unwrap_or(head);
    let from_block = parse_arg_u64(&args, "--from-block")
        .unwrap_or_else(|| to_block.saturating_sub(blocks_window.saturating_sub(1)));

    let aave_pool = Address::from_str(AAVE_V3_POOL_BASE)?;
    let aave_data = Address::from_str(AAVE_V3_DATA_PROVIDER_BASE)?;
    let balancer_vault = Address::from_str(BALANCER_V2_VAULT_BASE)?;
    let oracle_addr = Address::from_str(BASE_GAS_PRICE_ORACLE)?;
    let data_provider = IAaveProtocolDataProvider::new(aave_data, &provider);
    let oracle = IGasPriceOracle::new(oracle_addr, &provider);

    let started_utc = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs().to_string())
        .unwrap_or_else(|_| "0".to_string());
    info!(
        rpc = %rpc_url,
        from_block,
        to_block,
        span = to_block.saturating_sub(from_block) + 1,
        "Starting read-only Base MEV & liquidation evidence collection"
    );

    let mut candidate_hashes: BTreeMap<B256, &'static str> = BTreeMap::new();
    let mut swap_counts: HashMap<B256, usize> = HashMap::new();
    let mut incomplete_ranges: Vec<String> = Vec::new();
    let mut rpc_errors = 0_u64;
    let mut skipped_txs = 0_u64;

    let mut cur = from_block;
    while cur <= to_block {
        let end = (cur + LOG_CHUNK_BLOCKS - 1).min(to_block);

        let liq_filter = Filter::new()
            .address(aave_pool)
            .event_signature(IAaveV3Pool::LiquidationCall::SIGNATURE_HASH)
            .from_block(cur)
            .to_block(end);
        match provider.get_logs(&liq_filter).await {
            Ok(logs) => {
                for l in logs {
                    if let Some(h) = l.transaction_hash {
                        candidate_hashes.insert(h, "LIQUIDATION");
                    }
                }
            }
            Err(e) => {
                rpc_errors += 1;
                incomplete_ranges.push(format!("Liq:{cur}-{end}"));
                warn!(cur, end, "get_logs LiquidationCall failed: {e}");
            }
        }

        let fl_filter = Filter::new()
            .address(balancer_vault)
            .event_signature(IBalancerV2Vault::FlashLoan::SIGNATURE_HASH)
            .from_block(cur)
            .to_block(end);
        match provider.get_logs(&fl_filter).await {
            Ok(logs) => {
                for l in logs {
                    if let Some(h) = l.transaction_hash {
                        candidate_hashes.entry(h).or_insert("FLASHLOAN_ARB");
                    }
                }
            }
            Err(e) => {
                rpc_errors += 1;
                incomplete_ranges.push(format!("Flash:{cur}-{end}"));
                warn!(cur, end, "get_logs FlashLoan failed: {e}");
            }
        }

        for sig in [
            IUniswapV2Pair::Swap::SIGNATURE_HASH,
            IUniswapV3Pool::Swap::SIGNATURE_HASH,
        ] {
            let sw_filter = Filter::new()
                .event_signature(sig)
                .from_block(cur)
                .to_block(end);
            match provider.get_logs(&sw_filter).await {
                Ok(logs) => {
                    for l in logs {
                        if let Some(h) = l.transaction_hash {
                            *swap_counts.entry(h).or_insert(0) += 1;
                        }
                    }
                }
                Err(e) => {
                    rpc_errors += 1;
                    incomplete_ranges.push(format!("Swap:{cur}-{end}"));
                    warn!(cur, end, "get_logs Swap failed: {e}");
                }
            }
        }

        cur = end + 1;
    }

    for (h, cnt) in swap_counts {
        if cnt >= 2 {
            candidate_hashes.entry(h).or_insert("MULTI_DEX_SWAP");
        }
    }

    info!(candidates = candidate_hashes.len(), rpc_errors, "Log scan complete; fetching receipts");

    let mut conn = init_db(&out_db)?;
    let mut csv_wtr = csv::Writer::from_path(&out_csv)?;
    csv_wtr.write_record([
        "tx_hash",
        "block_number",
        "tx_index",
        "sender",
        "to_addr",
        "category",
        "success",
        "gas_used",
        "effective_gas_price_wei",
        "base_fee_wei",
        "priority_fee_wei",
        "reconstructed_l2_fee_wei",
        "reconstructed_l1_fee_wei",
        "observed_protocol_events",
        "observed_token_deltas",
        "reconstructed_gross_pnl_status",
        "estimated_net_pnl_status",
        "outcome_classification",
    ])?;

    let mut block_base_fees: HashMap<u64, Option<u64>> = HashMap::new();
    let mut priority_fees_gwei: Vec<f64> = Vec::new();
    let mut low_tip_wins = 0_u64;
    let mut unavailable_fee_txs = 0_u64;
    let mut classification_counts: HashMap<&'static str, u64> = HashMap::new();
    let mut analyzed = 0_u64;

    for (tx_hash, category) in candidate_hashes {
        let Ok(Some(receipt)) = provider.get_transaction_receipt(tx_hash).await else {
            rpc_errors += 1;
            skipped_txs += 1;
            continue;
        };
        let Ok(Some(tx_obj)) = provider.get_transaction_by_hash(tx_hash).await else {
            rpc_errors += 1;
            skipped_txs += 1;
            continue;
        };

        let Some(blk_num) = receipt.block_number else {
            skipped_txs += 1;
            continue;
        };
        let tx_idx = receipt.transaction_index.unwrap_or(0);

        let base_fee_opt = match block_base_fees.get(&blk_num) {
            Some(&bf) => bf,
            None => {
                let bf = match provider
                    .get_block_by_number(BlockNumberOrTag::Number(blk_num), BlockTransactionsKind::Hashes)
                    .await
                {
                    Ok(Some(b)) => b.header.base_fee_per_gas,
                    _ => {
                        rpc_errors += 1;
                        None
                    }
                };
                block_base_fees.insert(blk_num, bf);
                bf
            }
        };

        let fee_metrics = compute_fee_metrics(
            Some(receipt.gas_used),
            Some(receipt.effective_gas_price),
            base_fee_opt,
        );

        let l1_fee_opt: Option<u128> = match oracle
            .getL1Fee(Bytes::from(tx_obj.input().to_vec()))
            .block(BlockId::number(blk_num))
            .call()
            .await
        {
            Ok(res) => res._0.try_into().ok(),
            Err(_) => None,
        };

        let success = receipt.status();
        let sender = receipt.from;
        let to_addr = tx_obj.to().unwrap_or(Address::ZERO);

        if fee_metrics.priority_fee_wei.is_none() {
            unavailable_fee_txs += 1;
        } else if success && (category == "LIQUIDATION" || category == "FLASHLOAN_ARB") {
            let prio_gwei = (fee_metrics.priority_fee_wei.unwrap() as f64) / 1e9_f64;
            priority_fees_gwei.push(prio_gwei);
            if prio_gwei < 0.01 {
                low_tip_wins += 1;
            }
        }

        let mut tracked_entities = HashSet::new();
        tracked_entities.insert(sender);
        if to_addr != Address::ZERO {
            tracked_entities.insert(to_addr);
        }

        let mut v2_swaps = 0_u64;
        let mut v3_swaps = 0_u64;
        let mut flashloans = 0_u64;
        let mut liquidations = 0_u64;
        let mut transfers: Vec<(Address, Address, Address, U256)> = Vec::new();
        let mut liq_records = Vec::new();

        for log in receipt.inner.logs() {
            if let Ok(ev) = IBalancerV2Vault::FlashLoan::decode_log(&log.inner, true) {
                flashloans += 1;
                tracked_entities.insert(ev.recipient);
            } else if let Ok(ev) = IAaveV3Pool::LiquidationCall::decode_log(&log.inner, true) {
                liquidations += 1;
                tracked_entities.insert(ev.liquidator);
                liq_records.push((
                    ev.collateralAsset,
                    ev.debtAsset,
                    ev.debtToCover,
                    ev.liquidatedCollateralAmount,
                    ev.liquidator,
                    ev.receiveAToken,
                ));
            } else if IUniswapV2Pair::Swap::decode_log(&log.inner, true).is_ok() {
                v2_swaps += 1;
            } else if IUniswapV3Pool::Swap::decode_log(&log.inner, true).is_ok() {
                v3_swaps += 1;
            } else if let Ok(ev) = IERC20Events::Transfer::decode_log(&log.inner, true) {
                transfers.push((log.address(), ev.from, ev.to, ev.value));
            } else if let Ok(ev) = IWETH9Events::Deposit::decode_log(&log.inner, true) {
                if tracked_entities.contains(&ev.dst) {
                    transfers.push((log.address(), Address::ZERO, ev.dst, ev.wad));
                }
            } else if let Ok(ev) = IWETH9Events::Withdrawal::decode_log(&log.inner, true) {
                if tracked_entities.contains(&ev.src) {
                    transfers.push((log.address(), ev.src, Address::ZERO, ev.wad));
                }
            }
        }

        let mut deltas: HashMap<Address, I256> = HashMap::new();
        for (tok, from, to, val) in transfers {
            accumulate_transfer_deltas(&mut deltas, &tracked_entities, tok, from, to, val);
        }

        let classification = classify_outcome(success, &deltas, liquidations > 0);
        *classification_counts.entry(classification.as_str()).or_insert(0) += 1;

        let events_str = format!(
            "V2Swap:{v2_swaps},V3Swap:{v3_swaps},FlashLoan:{flashloans},Liq:{liquidations}"
        );
        let delta_summary = deltas
            .iter()
            .filter(|(_, v)| !v.is_zero())
            .map(|(k, v)| format!("{k:#x}:{v}"))
            .collect::<Vec<_>>()
            .join(";");
        let gross_status = match classification {
            OutcomeClassification::Reverted => "REVERTED_NO_GROSS_GAIN",
            OutcomeClassification::UnobservableOrZeroDelta => "UNOBSERVABLE",
            _ => "UNVALUED_TOKEN_DELTAS_ONLY",
        };
        let net_status = match classification {
            OutcomeClassification::Reverted => "REVERTED_GAS_LOSS",
            _ => "NOT_RECONSTRUCTED_WITHOUT_HISTORICAL_PRICES_AND_INTERNAL_STATE",
        };

        let base_fee_str = fee_metrics
            .base_fee_wei
            .map(|v| v.to_string())
            .unwrap_or_else(|| "UNAVAILABLE".to_string());
        let prio_fee_str = fee_metrics
            .priority_fee_wei
            .map(|v| v.to_string())
            .unwrap_or_else(|| "UNAVAILABLE".to_string());
        let l2_fee_str = fee_metrics
            .l2_fee_wei
            .map(|v| v.to_string())
            .unwrap_or_else(|| "UNAVAILABLE".to_string());
        let l1_fee_str = l1_fee_opt
            .map(|v| v.to_string())
            .unwrap_or_else(|| "UNAVAILABLE".to_string());

        let db_tx = conn.transaction()?;
        db_tx.execute(
            "INSERT OR REPLACE INTO mev_transactions (
                tx_hash, block_number, tx_index, sender, to_addr, category, success,
                gas_used, effective_gas_price_wei, base_fee_wei, priority_fee_wei,
                reconstructed_l2_fee_wei, reconstructed_l1_fee_wei,
                observed_protocol_events, observed_token_deltas,
                reconstructed_gross_pnl_status, estimated_net_pnl_status, outcome_classification
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
            params![
                format!("{tx_hash:#x}"),
                blk_num as i64,
                tx_idx as i64,
                format!("{sender:#x}"),
                format!("{to_addr:#x}"),
                category,
                if success { 1 } else { 0 },
                receipt.gas_used as i64,
                receipt.effective_gas_price.to_string(),
                base_fee_str,
                prio_fee_str,
                l2_fee_str,
                l1_fee_str,
                events_str,
                delta_summary,
                gross_status,
                net_status,
                classification.as_str(),
            ],
        )?;

        for (col, debt, repay, seized, liquidator, rec_a) in liq_records {
            let (hist_bonus, latest_bonus, param_blk, param_status) = match data_provider
                .getReserveConfigurationData(col)
                .block(BlockId::number(blk_num))
                .call()
                .await
            {
                Ok(cfg_res) => {
                    let b: i64 = cfg_res.liquidationBonus.try_into().unwrap_or(0);
                    (Some(b), None, Some(blk_num as i64), "HISTORICAL_VERIFIED")
                }
                Err(_) => match data_provider.getReserveConfigurationData(col).call().await {
                    Ok(cfg_res) => {
                        let b: i64 = cfg_res.liquidationBonus.try_into().unwrap_or(0);
                        (None, Some(b), None, "PRUNED_LATEST_ONLY")
                    }
                    Err(_) => (None, None, None, "UNAVAILABLE"),
                },
            };

            db_tx.execute(
                "INSERT INTO aave_liquidations (
                    tx_hash, block_number, collateral_asset, debt_asset, debt_to_cover,
                    liquidated_collateral, historical_liquidation_bonus_bps,
                    latest_fallback_bonus_bps, reserve_params_block, reserve_params_status,
                    liquidator, receive_atoken
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                ON CONFLICT(tx_hash, collateral_asset, debt_asset, liquidator) DO UPDATE SET
                    historical_liquidation_bonus_bps = COALESCE(excluded.historical_liquidation_bonus_bps, aave_liquidations.historical_liquidation_bonus_bps),
                    latest_fallback_bonus_bps = excluded.latest_fallback_bonus_bps,
                    reserve_params_block = COALESCE(excluded.reserve_params_block, aave_liquidations.reserve_params_block),
                    reserve_params_status = excluded.reserve_params_status",
                params![
                    format!("{tx_hash:#x}"),
                    blk_num as i64,
                    format!("{col:#x}"),
                    format!("{debt:#x}"),
                    repay.to_string(),
                    seized.to_string(),
                    hist_bonus,
                    latest_bonus,
                    param_blk,
                    param_status,
                    format!("{liquidator:#x}"),
                    if rec_a { 1 } else { 0 },
                ],
            )?;
        }
        db_tx.commit()?;

        csv_wtr.write_record([
            format!("{tx_hash:#x}"),
            blk_num.to_string(),
            tx_idx.to_string(),
            format!("{sender:#x}"),
            format!("{to_addr:#x}"),
            category.to_string(),
            success.to_string(),
            receipt.gas_used.to_string(),
            receipt.effective_gas_price.to_string(),
            base_fee_str,
            prio_fee_str,
            l2_fee_str,
            l1_fee_str,
            events_str,
            delta_summary,
            gross_status.to_string(),
            net_status.to_string(),
            classification.as_str().to_string(),
        ])?;
        analyzed += 1;
    }
    csv_wtr.flush()?;

    conn.execute(
        "INSERT INTO collection_runs (started_utc, from_block, to_block, incomplete_ranges, rpc_errors, skipped_txs)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            started_utc,
            from_block as i64,
            to_block as i64,
            incomplete_ranges.join(","),
            rpc_errors as i64,
            skipped_txs as i64,
        ],
    )?;

    priority_fees_gwei.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let (min_tip, med_tip, p90_tip, max_tip) = compute_percentiles(&priority_fees_gwei);

    println!("\n=== PHASE 0.2.1 MEV & LIQUIDATION EVIDENCE SUMMARY ===");
    println!("Observation Period   : blocks {from_block}..{to_block}");
    println!("Transactions Saved   : {analyzed} (skipped={skipped_txs}, rpc_errors={rpc_errors}, fee_unavailable={unavailable_fee_txs})");
    println!("Incomplete Ranges    : {}", if incomplete_ranges.is_empty() { "NONE".to_string() } else { incomplete_ranges.join(", ") });
    println!("Classifications      : {:?}", classification_counts);
    println!("Priority Fees (valid baseFee only, n={}):", priority_fees_gwei.len());
    println!("  min={min_tip:.4} gwei | median={med_tip:.4} gwei | p90={p90_tip:.4} gwei | max={max_tip:.4} gwei");
    println!("Low-tip (<0.01 gwei) : {low_tip_wins}");
    println!("Outputs written      : {out_db}, {out_csv}");

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::LogData;

    #[test]
    fn test_canonical_event_topic_hashes() {
        assert_eq!(
            format!("{:#x}", IUniswapV2Pair::Swap::SIGNATURE_HASH),
            "0xd78ad95fa46c994b6551d0da85fc275fe613ce37657fb8d5e3d130840159d822"
        );
        assert_eq!(
            format!("{:#x}", IUniswapV3Pool::Swap::SIGNATURE_HASH),
            "0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67"
        );
        assert_eq!(
            format!("{:#x}", IERC20Events::Transfer::SIGNATURE_HASH),
            "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef"
        );
    }

    #[test]
    fn test_decode_real_format_uniswap_v2_and_v3_swap_logs() {
        let sender = Address::repeat_byte(0x11);
        let to = Address::repeat_byte(0x22);

        // V2 Swap log encode & decode
        let v2_ev = IUniswapV2Pair::Swap {
            sender,
            amount0In: U256::from(1000_u64),
            amount1In: U256::ZERO,
            amount0Out: U256::ZERO,
            amount1Out: U256::from(2500_u64),
            to,
        };
        let v2_raw = LogData::new_unchecked(
            vec![
                IUniswapV2Pair::Swap::SIGNATURE_HASH,
                B256::left_padding_from(sender.as_slice()),
                B256::left_padding_from(to.as_slice()),
            ],
            v2_ev.encode_data().into(),
        );
        let decoded_v2 = IUniswapV2Pair::Swap::decode_raw_log(v2_raw.topics(), &v2_raw.data, true).unwrap();
        assert_eq!(decoded_v2.amount0In, U256::from(1000_u64));
        assert_eq!(decoded_v2.amount1Out, U256::from(2500_u64));

        // V3 Swap log encode & decode
        let v3_ev = IUniswapV3Pool::Swap {
            sender,
            recipient: to,
            amount0: I256::try_from(500_i64).unwrap(),
            amount1: I256::try_from(-1200_i64).unwrap(),
            sqrtPriceX96: alloy::primitives::aliases::U160::from(12345_u64),
            liquidity: 99999_u128,
            tick: alloy::primitives::aliases::I24::try_from(-100_i32).unwrap(),
        };
        let v3_raw = LogData::new_unchecked(
            vec![
                IUniswapV3Pool::Swap::SIGNATURE_HASH,
                B256::left_padding_from(sender.as_slice()),
                B256::left_padding_from(to.as_slice()),
            ],
            v3_ev.encode_data().into(),
        );
        let decoded_v3 = IUniswapV3Pool::Swap::decode_raw_log(v3_raw.topics(), &v3_raw.data, true).unwrap();
        assert_eq!(decoded_v3.amount0, I256::try_from(500_i64).unwrap());
        assert_eq!(decoded_v3.amount1, I256::try_from(-1200_i64).unwrap());
    }

    #[test]
    fn test_missing_base_fee_produces_unavailable_priority_fee() {
        let missing = compute_fee_metrics(Some(200_000), Some(50_000_000), None);
        assert_eq!(missing.base_fee_wei, None);
        assert_eq!(missing.priority_fee_wei, None);
        assert_eq!(missing.l2_fee_wei, Some(10_000_000_000_000));

        let missing_gas = compute_fee_metrics(None, None, Some(10_000_000));
        assert_eq!(missing_gas.l2_fee_wei, None);
        assert_eq!(missing_gas.priority_fee_wei, None);

        let valid = compute_fee_metrics(Some(200_000), Some(50_000_000), Some(10_000_000));
        assert_eq!(valid.priority_fee_wei, Some(40_000_000));
    }

    #[test]
    fn test_positive_delta_never_produces_confirmed_profit_label() {
        let sender = Address::repeat_byte(0x01);
        let contract = Address::repeat_byte(0x02);
        let pool = Address::repeat_byte(0x03);
        let weth = Address::repeat_byte(0xAA);

        let mut entities = HashSet::new();
        entities.insert(sender);
        entities.insert(contract);

        let mut deltas = HashMap::new();
        accumulate_transfer_deltas(&mut deltas, &entities, weth, contract, pool, U256::from(100_u64));
        accumulate_transfer_deltas(&mut deltas, &entities, weth, pool, contract, U256::from(102_u64));

        let label = classify_outcome(true, &deltas, false);
        assert_eq!(label, OutcomeClassification::PositiveSingleTokenDeltaOnly);
        assert_ne!(label.as_str(), "CONFIRMED");
    }

    #[test]
    fn test_repeated_liquidation_insert_creates_no_duplicates() {
        let dir = std::env::temp_dir();
        let db = dir.join("cryp_qa_mev_evidence_dedup.db");
        let _ = std::fs::remove_file(&db);

        let conn = init_db(db.to_str().unwrap()).unwrap();
        for _ in 0..2 {
            conn.execute(
                "INSERT INTO aave_liquidations (
                    tx_hash, block_number, collateral_asset, debt_asset, debt_to_cover,
                    liquidated_collateral, historical_liquidation_bonus_bps,
                    latest_fallback_bonus_bps, reserve_params_block, reserve_params_status,
                    liquidator, receive_atoken
                ) VALUES ('0xtx1', 100, '0xcol', '0xdebt', '500', '525', NULL, 10500, NULL, 'PRUNED_LATEST_ONLY', '0xliq', 0)
                ON CONFLICT(tx_hash, collateral_asset, debt_asset, liquidator) DO UPDATE SET
                    reserve_params_status = excluded.reserve_params_status",
                [],
            )
            .unwrap();
        }
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM aave_liquidations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
        let _ = std::fs::remove_file(&db);
    }
}
