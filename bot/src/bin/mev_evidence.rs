use alloy::consensus::Transaction;
use alloy::eips::{BlockId, BlockNumberOrTag};
use alloy::primitives::{Address, B256, I256, U256};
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

    interface IProtocolEvents {
        event LiquidationCall(
            address indexed collateralAsset,
            address indexed debtAsset,
            address indexed user,
            uint256 debtToCover,
            uint256 liquidatedCollateralAmount,
            address liquidator,
            bool receiveAToken
        );

        event FlashLoan(
            address indexed recipient,
            address indexed token,
            uint256 amount,
            uint256 feeAmount
        );

        event SwapV2(
            address indexed sender,
            uint256 amount0In,
            uint256 amount1In,
            uint256 amount0Out,
            uint256 amount1Out,
            address indexed to
        );

        event SwapV3(
            address indexed sender,
            address indexed recipient,
            int256 amount0,
            int256 amount1,
            uint160 sqrtPriceX96,
            uint128 liquidity,
            int24 tick
        );

        event Transfer(address indexed from, address indexed to, uint256 value);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProfitClassification {
    Confirmed,
    Estimated,
    Unknown,
    Reverted,
}

impl ProfitClassification {
    fn as_str(&self) -> &'static str {
        match self {
            ProfitClassification::Confirmed => "CONFIRMED",
            ProfitClassification::Estimated => "ESTIMATED",
            ProfitClassification::Unknown => "UNKNOWN",
            ProfitClassification::Reverted => "REVERTED",
        }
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
            swap_count INTEGER NOT NULL,
            flashloan_count INTEGER NOT NULL,
            liquidation_count INTEGER NOT NULL,
            profit_classification TEXT NOT NULL,
            net_token_delta_summary TEXT NOT NULL,
            notes TEXT NOT NULL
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
            liquidation_bonus_bps INTEGER NOT NULL,
            reserve_params_source TEXT NOT NULL,
            liquidator TEXT NOT NULL,
            receive_atoken INTEGER NOT NULL
        )",
        [],
    )?;
    Ok(conn)
}

fn classify_profit_outcome(
    success: bool,
    token_deltas: &HashMap<Address, I256>,
    has_liquidation: bool,
) -> ProfitClassification {
    if !success {
        return ProfitClassification::Reverted;
    }
    let nonzero: Vec<(&Address, &I256)> = token_deltas.iter().filter(|(_, v)| !v.is_zero()).collect();
    if nonzero.len() == 1 && *nonzero[0].1 > I256::ZERO {
        return ProfitClassification::Confirmed;
    }
    if !nonzero.is_empty() && nonzero.iter().any(|(_, v)| **v > I256::ZERO) {
        return ProfitClassification::Estimated;
    }
    if has_liquidation {
        return ProfitClassification::Estimated;
    }
    ProfitClassification::Unknown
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
    let data_provider = IAaveProtocolDataProvider::new(aave_data, &provider);

    info!(
        rpc = %rpc_url,
        from_block,
        to_block,
        span = to_block.saturating_sub(from_block) + 1,
        "Starting read-only Base MEV & liquidation evidence collection"
    );

    // 1. Scan logs in 100-block chunks for LiquidationCall, FlashLoan, and SwapV2/SwapV3
    let mut candidate_hashes: BTreeMap<B256, &'static str> = BTreeMap::new();
    let mut swap_counts: HashMap<B256, usize> = HashMap::new();
    let mut rpc_errors = 0_u64;

    let mut cur = from_block;
    while cur <= to_block {
        let end = (cur + LOG_CHUNK_BLOCKS - 1).min(to_block);

        // Aave V3 LiquidationCall
        let liq_filter = Filter::new()
            .address(aave_pool)
            .event_signature(IProtocolEvents::LiquidationCall::SIGNATURE_HASH)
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
                warn!(cur, end, "get_logs LiquidationCall failed: {e}");
            }
        }

        // Balancer V2 FlashLoan
        let fl_filter = Filter::new()
            .address(balancer_vault)
            .event_signature(IProtocolEvents::FlashLoan::SIGNATURE_HASH)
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
                warn!(cur, end, "get_logs FlashLoan failed: {e}");
            }
        }

        // SwapV2 & SwapV3 (2+ swaps in same tx indicates potential multi-DEX routing/arb)
        for sig in [
            IProtocolEvents::SwapV2::SIGNATURE_HASH,
            IProtocolEvents::SwapV3::SIGNATURE_HASH,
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
        "effective_gas_price_gwei",
        "base_fee_gwei",
        "priority_fee_gwei",
        "swap_count",
        "flashloan_count",
        "liquidation_count",
        "profit_classification",
        "net_token_delta_summary",
    ])?;

    let mut block_base_fees: HashMap<u64, u128> = HashMap::new();
    let mut priority_fees_gwei: Vec<f64> = Vec::new();
    let mut low_tip_wins = 0_u64;
    let mut classification_counts: HashMap<&'static str, u64> = HashMap::new();
    let mut analyzed = 0_u64;

    for (tx_hash, category) in candidate_hashes {
        let Ok(Some(receipt)) = provider.get_transaction_receipt(tx_hash).await else {
            rpc_errors += 1;
            continue;
        };
        let Ok(Some(tx_obj)) = provider.get_transaction_by_hash(tx_hash).await else {
            rpc_errors += 1;
            continue;
        };

        let blk_num = receipt.block_number.unwrap_or(0);
        let tx_idx = receipt.transaction_index.unwrap_or(0);
        let base_fee = match block_base_fees.get(&blk_num) {
            Some(&bf) => bf,
            None => {
                let bf = provider
                    .get_block_by_number(BlockNumberOrTag::Number(blk_num), BlockTransactionsKind::Hashes)
                    .await
                    .ok()
                    .flatten()
                    .and_then(|b| b.header.base_fee_per_gas)
                    .unwrap_or(0) as u128;
                block_base_fees.insert(blk_num, bf);
                bf
            }
        };

        let eff_price = receipt.effective_gas_price;
        let prio_fee = eff_price.saturating_sub(base_fee);
        let prio_gwei = (prio_fee as f64) / 1e9_f64;
        let gas_used = receipt.gas_used;
        let success = receipt.status();
        let sender = receipt.from;
        let to_addr = tx_obj.to().unwrap_or(Address::ZERO);

        if success && (category == "LIQUIDATION" || category == "FLASHLOAN_ARB") {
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

        let mut swaps = 0_u64;
        let mut flashloans = 0_u64;
        let mut liquidations = 0_u64;
        let mut transfers: Vec<(Address, Address, Address, U256)> = Vec::new();
        let mut liq_records = Vec::new();

        for log in receipt.inner.logs() {
            if let Ok(ev) = IProtocolEvents::FlashLoan::decode_log(&log.inner, true) {
                flashloans += 1;
                tracked_entities.insert(ev.recipient);
            } else if let Ok(ev) = IProtocolEvents::LiquidationCall::decode_log(&log.inner, true) {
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
            } else if IProtocolEvents::SwapV2::decode_log(&log.inner, true).is_ok()
                || IProtocolEvents::SwapV3::decode_log(&log.inner, true).is_ok()
            {
                swaps += 1;
            } else if let Ok(ev) = IProtocolEvents::Transfer::decode_log(&log.inner, true) {
                transfers.push((log.address(), ev.from, ev.to, ev.value));
            }
        }

        let mut deltas: HashMap<Address, I256> = HashMap::new();
        for (tok, from, to, val) in transfers {
            accumulate_transfer_deltas(&mut deltas, &tracked_entities, tok, from, to, val);
        }

        let classification = classify_profit_outcome(success, &deltas, liquidations > 0);
        *classification_counts.entry(classification.as_str()).or_insert(0) += 1;

        let delta_summary = deltas
            .iter()
            .filter(|(_, v)| !v.is_zero())
            .map(|(k, v)| format!("{k:#x}:{v}"))
            .collect::<Vec<_>>()
            .join(";");

        let db_tx = conn.transaction()?;
        db_tx.execute(
            "INSERT OR REPLACE INTO mev_transactions (
                tx_hash, block_number, tx_index, sender, to_addr, category, success,
                gas_used, effective_gas_price_wei, base_fee_wei, priority_fee_wei,
                swap_count, flashloan_count, liquidation_count, profit_classification,
                net_token_delta_summary, notes
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
            params![
                format!("{tx_hash:#x}"),
                blk_num as i64,
                tx_idx as i64,
                format!("{sender:#x}"),
                format!("{to_addr:#x}"),
                category,
                if success { 1 } else { 0 },
                gas_used as i64,
                eff_price.to_string(),
                base_fee.to_string(),
                prio_fee.to_string(),
                swaps as i64,
                flashloans as i64,
                liquidations as i64,
                classification.as_str(),
                delta_summary,
                "",
            ],
        )?;

        for (col, debt, repay, seized, liquidator, rec_a) in liq_records {
            let (bonus_bps, param_src) = match data_provider
                .getReserveConfigurationData(col)
                .block(BlockId::number(blk_num))
                .call()
                .await
            {
                Ok(cfg_res) => (cfg_res.liquidationBonus.try_into().unwrap_or(0_u64), "HISTORICAL_BLOCK"),
                Err(_) => match data_provider.getReserveConfigurationData(col).call().await {
                    Ok(cfg_res) => (cfg_res.liquidationBonus.try_into().unwrap_or(0_u64), "LATEST_FALLBACK"),
                    Err(_) => (0_u64, "UNAVAILABLE"),
                },
            };
            db_tx.execute(
                "INSERT INTO aave_liquidations (
                    tx_hash, block_number, collateral_asset, debt_asset, debt_to_cover,
                    liquidated_collateral, liquidation_bonus_bps, reserve_params_source,
                    liquidator, receive_atoken
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    format!("{tx_hash:#x}"),
                    blk_num as i64,
                    format!("{col:#x}"),
                    format!("{debt:#x}"),
                    repay.to_string(),
                    seized.to_string(),
                    bonus_bps as i64,
                    param_src,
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
            gas_used.to_string(),
            format!("{:.4}", (eff_price as f64) / 1e9_f64),
            format!("{:.4}", (base_fee as f64) / 1e9_f64),
            format!("{prio_gwei:.4}"),
            swaps.to_string(),
            flashloans.to_string(),
            liquidations.to_string(),
            classification.as_str().to_string(),
            delta_summary,
        ])?;
        analyzed += 1;
    }
    csv_wtr.flush()?;

    priority_fees_gwei.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let (min_tip, med_tip, p90_tip, max_tip) = compute_percentiles(&priority_fees_gwei);

    println!("\n=== PHASE 0.2 MEV & LIQUIDATION EVIDENCE SUMMARY ===");
    println!("Observation Period : blocks {from_block}..{to_block}");
    println!("Transactions Saved : {analyzed} (RPC errors: {rpc_errors})");
    println!("Classifications    : {:?}", classification_counts);
    println!("Priority Fees (Liq/FlashLoan wins, n={}):", priority_fees_gwei.len());
    println!("  min={min_tip:.4} gwei | median={med_tip:.4} gwei | p90={p90_tip:.4} gwei | max={max_tip:.4} gwei");
    println!("Low-tip (<0.01 gwei) wins: {low_tip_wins}");
    println!("Outputs written    : {out_db}, {out_csv}");

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_transfer_delta_and_classification() {
        let sender = Address::repeat_byte(0x01);
        let contract = Address::repeat_byte(0x02);
        let pool = Address::repeat_byte(0x03);
        let weth = Address::repeat_byte(0xAA);

        let mut entities = HashSet::new();
        entities.insert(sender);
        entities.insert(contract);

        let mut deltas = HashMap::new();
        // Borrow/send 100, receive 102 back -> +2 WETH confirmed
        accumulate_transfer_deltas(&mut deltas, &entities, weth, contract, pool, U256::from(100_u64));
        accumulate_transfer_deltas(&mut deltas, &entities, weth, pool, contract, U256::from(102_u64));

        assert_eq!(deltas.get(&weth).copied(), Some(I256::try_from(2_u64).unwrap()));
        assert_eq!(
            classify_profit_outcome(true, &deltas, false),
            ProfitClassification::Confirmed
        );
        assert_eq!(
            classify_profit_outcome(false, &deltas, false),
            ProfitClassification::Reverted
        );
    }

    #[test]
    fn test_percentiles() {
        let (min, med, p90, max) = compute_percentiles(&[0.1, 0.2, 0.5, 1.0, 2.0]);
        assert_eq!(min, 0.1);
        assert_eq!(med, 0.5);
        assert_eq!(p90, 2.0);
        assert_eq!(max, 2.0);
    }
}
