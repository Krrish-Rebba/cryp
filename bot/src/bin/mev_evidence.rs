use alloy::consensus::Transaction;
use alloy::eips::{BlockId, BlockNumberOrTag};
use alloy::primitives::{Address, Bytes, B256, I256, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::rpc::types::{BlockTransactionsKind, Filter};
use alloy::sol;
use alloy::sol_types::SolEvent;
use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::env;
use std::str::FromStr;
use tracing::{info, warn};

const AAVE_V3_POOL_BASE: &str = "0xA238Dd80C259a72e81d7e4664a9801593F98d1c5";
const AAVE_V3_DATA_PROVIDER_BASE: &str = "0x2d8A3C5677189723C4cB8873CfC9c8976FDF38AC";
const BALANCER_V2_VAULT_BASE: &str = "0xBA12222222228d8Ba445958a75a0704d566BF2C8";
const BASE_GAS_PRICE_ORACLE: &str = "0x420000000000000000000000000000000000000F";
const DEFAULT_LOG_CHUNK_BLOCKS: u64 = 100;
const MAX_RPC_RETRIES: u32 = 4;
const RETRY_BASE_DELAY_MS: u64 = 500;
const CURRENT_SCHEMA_VERSION: i32 = 7;

const BASE_UNISWAP_V2_FACTORY: &str = "0x8909Dc15e40173Ff4699343b6eB8132c65e18eC6";
const BASE_UNISWAP_V3_FACTORY: &str = "0x33128a8fC17869897dcE68Ed026d694621f6FDfD";
const BASE_AERODROME_V2_FACTORY: &str = "0x420DD381b31aEf6683db6B902084cB0FFECe40Da";
const BASE_AERODROME_CL_FACTORY: &str = "0x5e7BB104d84c7CB9B682AaC2F3d509f5F406809A";

const BASE_REGISTRY_ANCHORS: &[&str] = &[
    "0x4200000000000000000000000000000000000006", // WETH
    "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913", // USDC
];
const BASE_REGISTRY_TOKENS: &[&str] = &[
    "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913", // USDC
    "0xcbB7C0000aB88B473b1f5aFd9ef808440eed33Bf", // cbBTC
    "0x940181a94A35A4569E4529A3CDfB74e38FD98631", // AERO
    "0x0b3e328455c4059EEb9e3f84b5543F74E24e7E1b", // VIRTUAL
    "0x2Ae3F1Ec7F1F5012CFEab0185bfc7aa3cf0DEc22", // cbETH
    "0xd9aAEc86B65D86f6A7B5B1b0c42FFA531710b6CA", // USDbC
];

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

    #[sol(rpc)]
    interface IUniswapV2Factory {
        function getPair(address tokenA, address tokenB) external view returns (address pair);
    }

    #[sol(rpc)]
    interface IUniswapV3Factory {
        function getPool(address tokenA, address tokenB, uint24 fee) external view returns (address pool);
    }

    #[sol(rpc)]
    interface IAerodromeV2Factory {
        function getPool(address tokenA, address tokenB, bool stable) external view returns (address pool);
    }

    #[sol(rpc)]
    interface IAerodromeCLFactory {
        function getPool(address tokenA, address tokenB, int24 tickSpacing) external view returns (address pool);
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

fn parse_receipt_l1_fee_wei(receipt_json: &serde_json::Value) -> Option<u128> {
    let hex_str = receipt_json.get("l1Fee")?.as_str()?;
    let trimmed = hex_str.trim().strip_prefix("0x").unwrap_or(hex_str.trim());
    u128::from_str_radix(trimmed, 16).ok()
}

fn classify_swap_structure(
    v2_swaps: u64,
    v3_swaps: u64,
    distinct_pool_count: usize,
) -> &'static str {
    let total = v2_swaps + v3_swaps;
    if total == 0 {
        "NO_SWAP_EVENTS"
    } else if total == 1 {
        "SINGLE_SWAP_EVENT"
    } else if distinct_pool_count >= 2 {
        "MULTIPLE_DISTINCT_POOLS"
    } else {
        "MULTIPLE_SWAP_EVENTS_SAME_POOL"
    }
}

/// Completeness gate for a collection run.
///
/// A run is `COMPLETE` if and only if ALL required evidence inputs succeeded with zero gaps:
/// - `failed_log_ranges.is_empty()` (no `eth_getLogs` chunk failed)
/// - `failed_receipt_lookups == 0` (no candidate failed `eth_getTransactionReceipt` / `eth_getTransactionByHash`)
/// - `missing_blocks == 0` (no block header/baseFee lookup failed)
/// - `incomplete_fee_txs == 0` (every analyzed tx has `priority_fee_wei` and either `actual_l1_fee_wei` or a valid `ORACLE_GETL1FEE_CALLDATA_ESTIMATE`)
/// - `l1_oracle_errors == 0` (no `GasPriceOracle.getL1Fee` call failed)
/// - `rpc_errors == 0` (no Aave reserve-parameter or other RPC error occurred)
/// - `skipped_txs == 0` (no candidate tx was skipped, including due to missing receipt `block_number` or `transaction_index`)
/// - `registry_ok`: when `--swap-scope registry` is used, `registry_attempted_lookups > 0 && registry_failed_lookups == 0`
///
/// Note: An unavailable `actual_l1_fee_wei` (receipt `l1Fee` absent) is NOT fatal by itself
/// when a valid, explicitly labelled `estimated_l1_data_fee_wei` (`ORACLE_GETL1FEE_CALLDATA_ESTIMATE`)
/// is available and `l1_oracle_errors == 0`.
fn compute_completeness_status(
    failed_log_ranges: &[String],
    failed_receipt_lookups: u64,
    missing_blocks: u64,
    incomplete_fee_txs: u64,
    l1_oracle_errors: u64,
    rpc_errors: u64,
    skipped_txs: u64,
    use_registry_scope: bool,
    registry_attempted_lookups: u64,
    registry_failed_lookups: u64,
) -> &'static str {
    let registry_ok =
        !use_registry_scope || (registry_attempted_lookups > 0 && registry_failed_lookups == 0);
    if failed_log_ranges.is_empty()
        && failed_receipt_lookups == 0
        && missing_blocks == 0
        && incomplete_fee_txs == 0
        && l1_oracle_errors == 0
        && rpc_errors == 0
        && skipped_txs == 0
        && registry_ok
    {
        "COMPLETE"
    } else {
        "INCOMPLETE"
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct RegistryProtocolStats {
    attempted: u64,
    succeeded: u64,
    failed: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RegistryLookupFailure {
    protocol: &'static str,
    token_a: String,
    token_b: String,
    params: String,
    error: String,
}

#[derive(Debug, Default)]
struct RegistryDiscoveryState {
    by_protocol: BTreeMap<&'static str, RegistryProtocolStats>,
    pools: Vec<Address>,
    seen_pools: HashSet<Address>,
    failures: Vec<RegistryLookupFailure>,
}

impl RegistryDiscoveryState {
    fn record_result(
        &mut self,
        protocol: &'static str,
        token_a: Address,
        token_b: Address,
        params: impl Into<String>,
        res: std::result::Result<Address, String>,
    ) {
        let stats = self.by_protocol.entry(protocol).or_default();
        stats.attempted += 1;
        match res {
            Ok(addr) => {
                stats.succeeded += 1;
                if addr != Address::ZERO && self.seen_pools.insert(addr) {
                    self.pools.push(addr);
                }
            }
            Err(err) => {
                stats.failed += 1;
                self.failures.push(RegistryLookupFailure {
                    protocol,
                    token_a: format!("{token_a:#x}"),
                    token_b: format!("{token_b:#x}"),
                    params: params.into(),
                    error: err,
                });
            }
        }
    }

    fn total_attempted(&self) -> u64 {
        self.by_protocol.values().map(|s| s.attempted).sum()
    }

    fn total_succeeded(&self) -> u64 {
        self.by_protocol.values().map(|s| s.succeeded).sum()
    }

    fn total_failed(&self) -> u64 {
        self.by_protocol.values().map(|s| s.failed).sum()
    }

    fn completeness_status(&self, use_registry_scope: bool) -> &'static str {
        if !use_registry_scope {
            "NOT_APPLICABLE"
        } else if self.total_failed() == 0 && self.total_attempted() > 0 {
            "COMPLETE"
        } else {
            "INCOMPLETE"
        }
    }
}

fn persist_registry_failures(
    conn: &Connection,
    started_utc: &str,
    from_block: u64,
    to_block: u64,
    failures: &[RegistryLookupFailure],
) -> Result<()> {
    for f in failures {
        conn.execute(
            "INSERT INTO registry_discovery_failures (
                run_started_utc, from_block, to_block, protocol, token_a, token_b, params, error_message
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                started_utc,
                from_block as i64,
                to_block as i64,
                f.protocol,
                f.token_a,
                f.token_b,
                f.params,
                f.error,
            ],
        )?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct L1FeeResolution {
    actual_l1_fee_wei: Option<u128>,
    estimated_l1_data_fee_wei: Option<u128>,
    l1_fee_method: &'static str,
    l1_for_total: Option<u128>,
    l1_oracle_error: bool,
    l1_fee_incomplete: bool,
}

/// Resolves Base L1 fee accounting without requiring `GasPriceOracle.getL1Fee` when the
/// transaction receipt already provides `actual_l1_fee_wei` (`l1Fee`).
fn resolve_l1_fee_accounting(
    actual_l1_fee_opt: Option<u128>,
    oracle_fallback_result: Option<Result<u128, ()>>,
) -> L1FeeResolution {
    if let Some(actual) = actual_l1_fee_opt {
        return L1FeeResolution {
            actual_l1_fee_wei: Some(actual),
            estimated_l1_data_fee_wei: None,
            l1_fee_method: "RECEIPT_L1_FEE",
            l1_for_total: Some(actual),
            l1_oracle_error: false,
            l1_fee_incomplete: false,
        };
    }
    match oracle_fallback_result {
        Some(Ok(est)) => L1FeeResolution {
            actual_l1_fee_wei: None,
            estimated_l1_data_fee_wei: Some(est),
            l1_fee_method: "ORACLE_GETL1FEE_CALLDATA_ESTIMATE",
            l1_for_total: Some(est),
            l1_oracle_error: false,
            l1_fee_incomplete: false,
        },
        Some(Err(())) => L1FeeResolution {
            actual_l1_fee_wei: None,
            estimated_l1_data_fee_wei: None,
            l1_fee_method: "UNAVAILABLE",
            l1_for_total: None,
            l1_oracle_error: true,
            l1_fee_incomplete: true,
        },
        None => L1FeeResolution {
            actual_l1_fee_wei: None,
            estimated_l1_data_fee_wei: None,
            l1_fee_method: "UNAVAILABLE",
            l1_for_total: None,
            l1_oracle_error: false,
            l1_fee_incomplete: true,
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HistoricalLookupFailure {
    ConfirmedArchivePruned,
    UnknownCause,
}

fn classify_historical_rpc_error(err_msg: &str) -> HistoricalLookupFailure {
    let lower = err_msg.to_ascii_lowercase();
    if lower.contains("missing trie node")
        || lower.contains("state has been pruned")
        || lower.contains("historical state is not available")
        || lower.contains("state not available")
        || lower.contains("old data not available")
    {
        HistoricalLookupFailure::ConfirmedArchivePruned
    } else {
        HistoricalLookupFailure::UnknownCause
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AaveReserveParamResolution {
    historical_liquidation_bonus_bps: Option<i64>,
    latest_fallback_bonus_bps: Option<i64>,
    reserve_params_block: Option<i64>,
    reserve_params_status: &'static str,
}

/// Resolves Aave V3 reserve parameters while strictly preserving the distinction between:
/// - `HISTORICAL_VERIFIED`: historical block call succeeded
/// - `PRUNED_LATEST_ONLY`: historical RPC error positively identified archive pruning, latest succeeded
/// - `HISTORICAL_LOOKUP_FAILED_LATEST_AVAILABLE`: historical RPC failed for unknown/transient cause, latest succeeded
/// - `UNAVAILABLE`: neither historical nor latest lookup succeeded
fn resolve_aave_reserve_params(
    blk_num: u64,
    historical_result: Result<i64, HistoricalLookupFailure>,
    latest_fallback_result: Option<Result<i64, ()>>,
) -> AaveReserveParamResolution {
    match historical_result {
        Ok(b) => AaveReserveParamResolution {
            historical_liquidation_bonus_bps: Some(b),
            latest_fallback_bonus_bps: None,
            reserve_params_block: Some(blk_num as i64),
            reserve_params_status: "HISTORICAL_VERIFIED",
        },
        Err(HistoricalLookupFailure::ConfirmedArchivePruned) => match latest_fallback_result {
            Some(Ok(b)) => AaveReserveParamResolution {
                historical_liquidation_bonus_bps: None,
                latest_fallback_bonus_bps: Some(b),
                reserve_params_block: None,
                reserve_params_status: "PRUNED_LATEST_ONLY",
            },
            _ => AaveReserveParamResolution {
                historical_liquidation_bonus_bps: None,
                latest_fallback_bonus_bps: None,
                reserve_params_block: None,
                reserve_params_status: "UNAVAILABLE",
            },
        },
        Err(HistoricalLookupFailure::UnknownCause) => match latest_fallback_result {
            Some(Ok(b)) => AaveReserveParamResolution {
                historical_liquidation_bonus_bps: None,
                latest_fallback_bonus_bps: Some(b),
                reserve_params_block: None,
                reserve_params_status: "HISTORICAL_LOOKUP_FAILED_LATEST_AVAILABLE",
            },
            _ => AaveReserveParamResolution {
                historical_liquidation_bonus_bps: None,
                latest_fallback_bonus_bps: None,
                reserve_params_block: None,
                reserve_params_status: "UNAVAILABLE",
            },
        },
    }
}

/// Separate liquidation-parameter completeness status.
///
/// Overall run `COMPLETE` reflects log/receipt/block/L1+L2-fee/oracle completeness;
/// Aave historical parameter completeness is tracked separately here so archive-pruned
/// or failed historical lookups are never misclassified as `HISTORICAL_VERIFIED`.
fn compute_aave_param_completeness(
    hist_verified: u64,
    lookup_failed_latest: u64,
    confirmed_pruned_latest: u64,
    unavailable: u64,
) -> &'static str {
    if hist_verified == 0
        && lookup_failed_latest == 0
        && confirmed_pruned_latest == 0
        && unavailable == 0
    {
        "NO_LIQUIDATIONS_OBSERVED"
    } else if unavailable > 0 {
        "INCOMPLETE_UNAVAILABLE"
    } else if lookup_failed_latest > 0 {
        "PARTIAL_HISTORICAL_LOOKUP_FAILED_LATEST_AVAILABLE"
    } else if confirmed_pruned_latest > 0 {
        "PARTIAL_CONFIRMED_ARCHIVE_PRUNED"
    } else {
        "HISTORICALLY_COMPLETE"
    }
}

fn extract_required_receipt_coords(
    block_number: Option<u64>,
    transaction_index: Option<u64>,
) -> Option<(u64, u64)> {
    match (block_number, transaction_index) {
        (Some(blk), Some(idx)) => Some((blk, idx)),
        _ => None,
    }
}

/// Resolves the CSV output path using per-run filenames by default so prior evidence is never
/// silently overwritten. Explicit `--out-csv` refuses to overwrite an existing file unless
/// `--overwrite-csv` is also passed.
fn resolve_csv_output_path(
    explicit_out_csv: Option<&str>,
    overwrite_csv: bool,
    started_utc: &str,
    from_block: u64,
    to_block: u64,
) -> Result<String> {
    let path = match explicit_out_csv.filter(|s| !s.trim().is_empty()) {
        Some(p) => p.to_string(),
        None => format!("mev_evidence_{started_utc}_{from_block}_{to_block}.csv"),
    };
    if std::path::Path::new(&path).exists() && !overwrite_csv {
        anyhow::bail!(
            "Refusing to overwrite existing CSV '{path}'. Omit --out-csv for a per-run filename or pass --overwrite-csv to replace it."
        );
    }
    Ok(path)
}

fn is_retryable_rpc_error(err_msg: &str) -> bool {
    let lower = err_msg.to_ascii_lowercase();
    if lower.contains("-32701") || lower.contains("specify an address") {
        return false;
    }
    lower.contains("429")
        || lower.contains("rate limit")
        || lower.contains("too many requests")
        || lower.contains("request limit")
        || lower.contains("timeout")
        || lower.contains("timed out")
        || lower.contains("temporarily unavailable")
        || lower.contains("502")
        || lower.contains("503")
        || lower.contains("504")
        || lower.contains("connection")
        || lower.contains("reset")
}

async fn retry_rpc_call<T, E, F, Fut>(mut op: F) -> std::result::Result<T, E>
where
    E: std::fmt::Display,
    F: FnMut() -> Fut,
    Fut: std::future::IntoFuture<Output = std::result::Result<T, E>>,
{
    let mut attempt = 0_u32;
    loop {
        match op().await {
            Ok(v) => return Ok(v),
            Err(e) => {
                if attempt >= MAX_RPC_RETRIES || !is_retryable_rpc_error(&e.to_string()) {
                    return Err(e);
                }
                let delay_ms = RETRY_BASE_DELAY_MS.saturating_mul(1_u64 << attempt);
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                attempt += 1;
            }
        }
    }
}

fn parse_arg_str(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
}

fn parse_arg_u64(args: &[String], flag: &str) -> Option<u64> {
    parse_arg_str(args, flag).and_then(|s| s.parse::<u64>().ok())
}

fn table_has_column(conn: &Connection, table: &str, col: &str) -> Result<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let cols: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .filter_map(|r| r.ok())
        .collect();
    Ok(cols.iter().any(|c| c == col))
}

fn table_exists(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
        params![table],
        |r| r.get::<_, i64>(0),
    )
    .unwrap_or(0)
        > 0
}

fn init_db(db_path: &str) -> Result<Connection> {
    let mut conn = Connection::open(db_path)?;
    let user_version: i32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;

    if user_version < CURRENT_SCHEMA_VERSION {
        let tx = conn.transaction()?;

        // Create v2 tables if fresh database
        if !table_exists(&tx, "mev_transactions") {
            tx.execute_batch(
                "CREATE TABLE mev_transactions (
                    tx_hash TEXT PRIMARY KEY,
                    block_number INTEGER NOT NULL,
                    tx_index INTEGER NOT NULL,
                    sender TEXT NOT NULL,
                    to_addr TEXT NOT NULL,
                    category TEXT NOT NULL,
                    swap_structure TEXT NOT NULL DEFAULT 'UNKNOWN',
                    distinct_pool_count INTEGER NOT NULL DEFAULT 0,
                    distinct_pool_addresses TEXT NOT NULL DEFAULT '',
                    success INTEGER NOT NULL,
                    gas_used INTEGER NOT NULL,
                    effective_gas_price_wei TEXT NOT NULL,
                    base_fee_wei TEXT NOT NULL,
                    priority_fee_wei TEXT NOT NULL,
                    reconstructed_l2_fee_wei TEXT NOT NULL,
                    actual_l1_fee_wei TEXT NOT NULL DEFAULT 'UNAVAILABLE',
                    estimated_l1_data_fee_wei TEXT NOT NULL DEFAULT 'UNAVAILABLE',
                    l1_fee_method TEXT NOT NULL DEFAULT 'UNAVAILABLE',
                    total_estimated_fee_wei TEXT NOT NULL DEFAULT 'UNAVAILABLE',
                    observed_protocol_events TEXT NOT NULL,
                    observed_token_deltas TEXT NOT NULL,
                    reconstructed_gross_pnl_status TEXT NOT NULL,
                    estimated_net_pnl_status TEXT NOT NULL,
                    outcome_classification TEXT NOT NULL
                );",
            )?;
        } else {
            // Migrate legacy Phase 0.2 or 0.2.1 mev_transactions preserving all existing rows
            if !table_has_column(&tx, "mev_transactions", "reconstructed_l2_fee_wei")? {
                // Phase 0.2 -> 0.2.2 non-destructive table rebuild
                tx.execute_batch(
                    "CREATE TABLE mev_transactions_v2 (
                        tx_hash TEXT PRIMARY KEY,
                        block_number INTEGER NOT NULL,
                        tx_index INTEGER NOT NULL,
                        sender TEXT NOT NULL,
                        to_addr TEXT NOT NULL,
                        category TEXT NOT NULL,
                        swap_structure TEXT NOT NULL DEFAULT 'MIGRATED_LEGACY',
                        distinct_pool_count INTEGER NOT NULL DEFAULT 0,
                        distinct_pool_addresses TEXT NOT NULL DEFAULT '',
                        success INTEGER NOT NULL,
                        gas_used INTEGER NOT NULL,
                        effective_gas_price_wei TEXT NOT NULL,
                        base_fee_wei TEXT NOT NULL,
                        priority_fee_wei TEXT NOT NULL,
                        reconstructed_l2_fee_wei TEXT NOT NULL,
                        actual_l1_fee_wei TEXT NOT NULL DEFAULT 'UNAVAILABLE',
                        estimated_l1_data_fee_wei TEXT NOT NULL DEFAULT 'UNAVAILABLE',
                        l1_fee_method TEXT NOT NULL DEFAULT 'UNAVAILABLE',
                        total_estimated_fee_wei TEXT NOT NULL DEFAULT 'UNAVAILABLE',
                        observed_protocol_events TEXT NOT NULL,
                        observed_token_deltas TEXT NOT NULL,
                        reconstructed_gross_pnl_status TEXT NOT NULL,
                        estimated_net_pnl_status TEXT NOT NULL,
                        outcome_classification TEXT NOT NULL
                    );
                    INSERT INTO mev_transactions_v2 (
                        tx_hash, block_number, tx_index, sender, to_addr, category,
                        success, gas_used, effective_gas_price_wei, base_fee_wei, priority_fee_wei,
                        reconstructed_l2_fee_wei, observed_protocol_events, observed_token_deltas,
                        reconstructed_gross_pnl_status, estimated_net_pnl_status, outcome_classification
                    )
                    SELECT
                        tx_hash, block_number, tx_index, sender, to_addr,
                        CASE WHEN category = 'MULTI_DEX_SWAP' THEN 'MULTI_SWAP_TX' ELSE category END,
                        success, gas_used, effective_gas_price_wei, base_fee_wei, priority_fee_wei,
                        'UNAVAILABLE',
                        'Swaps:' || swap_count || ',Flash:' || flashloan_count || ',Liq:' || liquidation_count,
                        net_token_delta_summary,
                        'MIGRATED_FROM_PHASE_0_2',
                        'MIGRATED_FROM_PHASE_0_2',
                        CASE
                            WHEN profit_classification = 'CONFIRMED' THEN 'POSITIVE_SINGLE_TOKEN_DELTA_ONLY'
                            WHEN profit_classification = 'ESTIMATED' THEN 'MIXED_TOKEN_DELTAS_OBSERVED'
                            WHEN profit_classification = 'REVERTED' THEN 'REVERTED'
                            ELSE 'UNOBSERVABLE_OR_ZERO_DELTA'
                        END
                    FROM mev_transactions;
                    DROP TABLE mev_transactions;
                    ALTER TABLE mev_transactions_v2 RENAME TO mev_transactions;",
                )?;
            } else {
                // Phase 0.2.1 -> 0.2.2 additive migration
                let adds = [
                    ("swap_structure", "TEXT NOT NULL DEFAULT 'MIGRATED_0_2_1'"),
                    ("distinct_pool_count", "INTEGER NOT NULL DEFAULT 0"),
                    ("distinct_pool_addresses", "TEXT NOT NULL DEFAULT ''"),
                    ("actual_l1_fee_wei", "TEXT NOT NULL DEFAULT 'UNAVAILABLE'"),
                    (
                        "estimated_l1_data_fee_wei",
                        "TEXT NOT NULL DEFAULT 'UNAVAILABLE'",
                    ),
                    ("l1_fee_method", "TEXT NOT NULL DEFAULT 'UNAVAILABLE'"),
                    (
                        "total_estimated_fee_wei",
                        "TEXT NOT NULL DEFAULT 'UNAVAILABLE'",
                    ),
                ];
                for (col, def) in adds {
                    if !table_has_column(&tx, "mev_transactions", col)? {
                        tx.execute(
                            &format!("ALTER TABLE mev_transactions ADD COLUMN {col} {def}"),
                            [],
                        )?;
                    }
                }
                tx.execute(
                    "UPDATE mev_transactions SET category = 'MULTI_SWAP_TX' WHERE category = 'MULTI_DEX_SWAP'",
                    [],
                )?;
            }
        }

        if !table_exists(&tx, "aave_liquidations") {
            tx.execute_batch(
                "CREATE TABLE aave_liquidations (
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
                );",
            )?;
        } else if !table_has_column(&tx, "aave_liquidations", "historical_liquidation_bonus_bps")? {
            // Phase 0.2 -> 0.2.2 migration preserving all liquidation records cleanly
            tx.execute_batch(
                "CREATE TABLE aave_liquidations_v2 (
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
                );
                INSERT OR IGNORE INTO aave_liquidations_v2 (
                    tx_hash, block_number, collateral_asset, debt_asset, debt_to_cover,
                    liquidated_collateral, historical_liquidation_bonus_bps, latest_fallback_bonus_bps,
                    reserve_params_block, reserve_params_status, liquidator, receive_atoken
                )
                SELECT
                    tx_hash, block_number, collateral_asset, debt_asset, debt_to_cover,
                    liquidated_collateral,
                    CASE WHEN reserve_params_source = 'HISTORICAL_BLOCK' THEN liquidation_bonus_bps ELSE NULL END,
                    CASE WHEN reserve_params_source = 'LATEST_FALLBACK' THEN liquidation_bonus_bps ELSE NULL END,
                    CASE WHEN reserve_params_source = 'HISTORICAL_BLOCK' THEN block_number ELSE NULL END,
                    CASE
                        WHEN reserve_params_source = 'HISTORICAL_BLOCK' THEN 'HISTORICAL_VERIFIED'
                        WHEN reserve_params_source = 'LATEST_FALLBACK' THEN 'HISTORICAL_LOOKUP_FAILED_LATEST_AVAILABLE'
                        ELSE 'UNAVAILABLE'
                    END,
                    liquidator, receive_atoken
                FROM aave_liquidations;
                DROP TABLE aave_liquidations;
                ALTER TABLE aave_liquidations_v2 RENAME TO aave_liquidations;",
            )?;
        }

        if !table_exists(&tx, "collection_runs") {
            tx.execute_batch(
                "CREATE TABLE collection_runs (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    started_utc TEXT NOT NULL,
                    from_block INTEGER NOT NULL,
                    to_block INTEGER NOT NULL,
                    completeness_status TEXT NOT NULL DEFAULT 'INCOMPLETE',
                    failed_log_ranges TEXT NOT NULL DEFAULT '',
                    failed_receipt_lookups INTEGER NOT NULL DEFAULT 0,
                    missing_blocks INTEGER NOT NULL DEFAULT 0,
                    incomplete_fee_txs INTEGER NOT NULL DEFAULT 0,
                    l1_oracle_errors INTEGER NOT NULL DEFAULT 0,
                    rpc_errors INTEGER NOT NULL DEFAULT 0,
                    skipped_txs INTEGER NOT NULL DEFAULT 0,
                    aave_pruned_fallback_count INTEGER NOT NULL DEFAULT 0,
                    aave_lookup_failed_latest_count INTEGER NOT NULL DEFAULT 0,
                    aave_param_unavailable_count INTEGER NOT NULL DEFAULT 0,
                    aave_param_completeness TEXT NOT NULL DEFAULT 'NO_LIQUIDATIONS_OBSERVED',
                    swap_scope TEXT NOT NULL DEFAULT 'ALL_POOLS_UNCONSTRAINED',
                    registry_completeness_status TEXT NOT NULL DEFAULT 'NOT_APPLICABLE',
                    registry_attempted_lookups INTEGER NOT NULL DEFAULT 0,
                    registry_succeeded_lookups INTEGER NOT NULL DEFAULT 0,
                    registry_failed_lookups INTEGER NOT NULL DEFAULT 0
                );",
            )?;
        } else {
            let adds = [
                ("completeness_status", "TEXT NOT NULL DEFAULT 'INCOMPLETE'"),
                ("failed_log_ranges", "TEXT NOT NULL DEFAULT ''"),
                ("failed_receipt_lookups", "INTEGER NOT NULL DEFAULT 0"),
                ("missing_blocks", "INTEGER NOT NULL DEFAULT 0"),
                ("incomplete_fee_txs", "INTEGER NOT NULL DEFAULT 0"),
                ("l1_oracle_errors", "INTEGER NOT NULL DEFAULT 0"),
                ("aave_pruned_fallback_count", "INTEGER NOT NULL DEFAULT 0"),
                (
                    "aave_lookup_failed_latest_count",
                    "INTEGER NOT NULL DEFAULT 0",
                ),
                ("aave_param_unavailable_count", "INTEGER NOT NULL DEFAULT 0"),
                (
                    "aave_param_completeness",
                    "TEXT NOT NULL DEFAULT 'NO_LIQUIDATIONS_OBSERVED'",
                ),
                (
                    "swap_scope",
                    "TEXT NOT NULL DEFAULT 'ALL_POOLS_UNCONSTRAINED'",
                ),
                (
                    "registry_completeness_status",
                    "TEXT NOT NULL DEFAULT 'NOT_APPLICABLE'",
                ),
                ("registry_attempted_lookups", "INTEGER NOT NULL DEFAULT 0"),
                ("registry_succeeded_lookups", "INTEGER NOT NULL DEFAULT 0"),
                ("registry_failed_lookups", "INTEGER NOT NULL DEFAULT 0"),
            ];
            for (col, def) in adds {
                if !table_has_column(&tx, "collection_runs", col)? {
                    tx.execute(
                        &format!("ALTER TABLE collection_runs ADD COLUMN {col} {def}"),
                        [],
                    )?;
                }
            }
            if table_has_column(&tx, "collection_runs", "incomplete_ranges")? {
                tx.execute(
                    "UPDATE collection_runs
                     SET failed_log_ranges = incomplete_ranges
                     WHERE failed_log_ranges = '' AND incomplete_ranges != ''",
                    [],
                )?;
            }
        }

        if user_version < 5 {
            // Pre-v5 runs labeled any historical lookup failure + latest fallback as `PRUNED_LATEST_ONLY`
            // without positively identifying archive pruning. Reclassify those unverified legacy rows
            // neutrally so they are never misrepresented as confirmed archive pruning.
            tx.execute(
                "UPDATE aave_liquidations
                 SET reserve_params_status = 'HISTORICAL_LOOKUP_FAILED_LATEST_AVAILABLE'
                 WHERE reserve_params_status = 'PRUNED_LATEST_ONLY'",
                [],
            )?;
            tx.execute(
                "UPDATE collection_runs
                 SET aave_lookup_failed_latest_count = aave_lookup_failed_latest_count + aave_pruned_fallback_count,
                     aave_pruned_fallback_count = 0,
                     aave_param_completeness = CASE
                         WHEN aave_param_completeness IN ('PARTIAL_PRUNED_LATEST_ONLY', 'PARTIAL_CONFIRMED_ARCHIVE_PRUNED')
                             THEN 'PARTIAL_HISTORICAL_LOOKUP_FAILED_LATEST_AVAILABLE'
                         ELSE aave_param_completeness
                     END
                 WHERE aave_pruned_fallback_count > 0
                    OR aave_param_completeness IN ('PARTIAL_PRUNED_LATEST_ONLY', 'PARTIAL_CONFIRMED_ARCHIVE_PRUNED')",
                [],
            )?;
        }

        if !table_exists(&tx, "scan_checkpoints") {
            tx.execute_batch(
                "CREATE TABLE scan_checkpoints (
                    from_block INTEGER NOT NULL,
                    to_block INTEGER NOT NULL,
                    swap_scope TEXT NOT NULL,
                    filter_kind TEXT NOT NULL,
                    chunk_from INTEGER NOT NULL,
                    chunk_to INTEGER NOT NULL,
                    PRIMARY KEY (from_block, to_block, swap_scope, filter_kind, chunk_from, chunk_to)
                );
                CREATE TABLE scan_candidates (
                    from_block INTEGER NOT NULL,
                    to_block INTEGER NOT NULL,
                    swap_scope TEXT NOT NULL,
                    tx_hash TEXT NOT NULL,
                    category TEXT NOT NULL,
                    PRIMARY KEY (from_block, to_block, swap_scope, tx_hash)
                );",
            )?;
        }

        if !table_exists(&tx, "registry_discovery_failures") {
            tx.execute_batch(
                "CREATE TABLE registry_discovery_failures (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    run_started_utc TEXT NOT NULL,
                    from_block INTEGER NOT NULL,
                    to_block INTEGER NOT NULL,
                    protocol TEXT NOT NULL,
                    token_a TEXT NOT NULL,
                    token_b TEXT NOT NULL,
                    params TEXT NOT NULL,
                    error_message TEXT NOT NULL
                );",
            )?;
        }

        tx.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION)?;
        tx.commit()?;
    }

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
    let nonzero: Vec<(&Address, &I256)> =
        token_deltas.iter().filter(|(_, v)| !v.is_zero()).collect();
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

#[derive(Debug, Default)]
struct CategoryFeeStats {
    samples: Vec<f64>,
    low_tip_count: u64,
}

impl CategoryFeeStats {
    fn record(&mut self, prio_gwei: f64) {
        self.samples.push(prio_gwei);
        if prio_gwei < 0.01 {
            self.low_tip_count += 1;
        }
    }

    fn summary_line(&self, label: &str) -> String {
        let mut s = self.samples.clone();
        s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let (min, med, p90, max) = compute_percentiles(&s);
        format!(
            "  {label:<24} n={:<4} | min={min:.4} | med={med:.4} | p90={p90:.4} | max={max:.4} gwei | <0.01gwei={}",
            s.len(),
            self.low_tip_count
        )
    }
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
    let explicit_out_csv = parse_arg_str(&args, "--out-csv");
    let overwrite_csv = args.iter().any(|a| a == "--overwrite-csv");
    let chunk_blocks = parse_arg_u64(&args, "--chunk-blocks")
        .unwrap_or(DEFAULT_LOG_CHUNK_BLOCKS)
        .max(1);
    let swap_scope_arg = parse_arg_str(&args, "--swap-scope").unwrap_or_else(|| "all".to_string());
    let use_registry_scope = match swap_scope_arg.as_str() {
        "all" => false,
        "registry" => true,
        other => anyhow::bail!("Unsupported --swap-scope '{other}'. Expected 'all' or 'registry'."),
    };
    let resume_run = args.iter().any(|a| a == "--resume");

    let url = rpc_url.parse().context("Invalid RPC URL")?;
    let provider = ProviderBuilder::new().on_http(url);

    let head = provider
        .get_block_number()
        .await
        .context("Failed to fetch head block")?;
    let to_block = parse_arg_u64(&args, "--to-block").unwrap_or(head);
    let from_block = parse_arg_u64(&args, "--from-block")
        .unwrap_or_else(|| to_block.saturating_sub(blocks_window.saturating_sub(1)));

    let started_utc = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs().to_string())
        .unwrap_or_else(|_| "0".to_string());

    let out_csv = resolve_csv_output_path(
        explicit_out_csv.as_deref(),
        overwrite_csv,
        &started_utc,
        from_block,
        to_block,
    )?;

    let aave_pool = Address::from_str(AAVE_V3_POOL_BASE)?;
    let aave_data = Address::from_str(AAVE_V3_DATA_PROVIDER_BASE)?;
    let balancer_vault = Address::from_str(BALANCER_V2_VAULT_BASE)?;
    let oracle_addr = Address::from_str(BASE_GAS_PRICE_ORACLE)?;
    let data_provider = IAaveProtocolDataProvider::new(aave_data, &provider);
    let oracle = IGasPriceOracle::new(oracle_addr, &provider);

    let mut registry_state = RegistryDiscoveryState::default();
    let swap_scope_label = if use_registry_scope {
        let v2_factory =
            IUniswapV2Factory::new(Address::from_str(BASE_UNISWAP_V2_FACTORY)?, &provider);
        let v3_factory =
            IUniswapV3Factory::new(Address::from_str(BASE_UNISWAP_V3_FACTORY)?, &provider);
        let aero_v2_factory =
            IAerodromeV2Factory::new(Address::from_str(BASE_AERODROME_V2_FACTORY)?, &provider);
        let aero_cl_factory =
            IAerodromeCLFactory::new(Address::from_str(BASE_AERODROME_CL_FACTORY)?, &provider);

        for anchor_s in BASE_REGISTRY_ANCHORS {
            let anchor = Address::from_str(anchor_s)?;
            for tok_s in BASE_REGISTRY_TOKENS {
                let tok = Address::from_str(tok_s)?;
                if anchor == tok {
                    continue;
                }
                let v2_res =
                    retry_rpc_call(|| async { v2_factory.getPair(anchor, tok).call().await })
                        .await
                        .map(|p| p.pair)
                        .map_err(|e| e.to_string());
                registry_state.record_result("Uniswap V2", anchor, tok, "none", v2_res);

                for stable in [false, true] {
                    let aero_v2_res = retry_rpc_call(|| async {
                        aero_v2_factory.getPool(anchor, tok, stable).call().await
                    })
                    .await
                    .map(|p| p.pool)
                    .map_err(|e| e.to_string());
                    registry_state.record_result(
                        "Aerodrome V2",
                        anchor,
                        tok,
                        format!("stable={stable}"),
                        aero_v2_res,
                    );
                }

                for fee in [100_u32, 500_u32, 3000_u32, 10000_u32] {
                    let fee_u24: alloy::primitives::Uint<24, 1> =
                        alloy::primitives::Uint::from(fee);
                    let v3_res = retry_rpc_call(|| async {
                        v3_factory.getPool(anchor, tok, fee_u24).call().await
                    })
                    .await
                    .map(|p| p.pool)
                    .map_err(|e| e.to_string());
                    registry_state.record_result(
                        "Uniswap V3",
                        anchor,
                        tok,
                        format!("fee={fee}"),
                        v3_res,
                    );
                }

                for ts in [1_i32, 50_i32, 100_i32, 200_i32, 2000_i32] {
                    let ts_i24: alloy::primitives::Signed<24, 1> =
                        ts.try_into().expect("valid int24");
                    let aero_cl_res = retry_rpc_call(|| async {
                        aero_cl_factory.getPool(anchor, tok, ts_i24).call().await
                    })
                    .await
                    .map(|p| p.pool)
                    .map_err(|e| e.to_string());
                    registry_state.record_result(
                        "Aerodrome Slipstream CL",
                        anchor,
                        tok,
                        format!("tickSpacing={ts}"),
                        aero_cl_res,
                    );
                }
            }
        }
        format!(
            "VALIDATED_POOL_REGISTRY:{}_POOLS",
            registry_state.pools.len()
        )
    } else {
        "ALL_POOLS_UNCONSTRAINED".to_string()
    };
    let registry_pools = &registry_state.pools;
    let registry_completeness = registry_state.completeness_status(use_registry_scope);
    let registry_failed_lookups = registry_state.total_failed();

    info!(
        rpc = %rpc_url,
        from_block,
        to_block,
        span = to_block.saturating_sub(from_block) + 1,
        chunk_blocks,
        swap_scope = %swap_scope_label,
        registry_completeness,
        registry_attempted = registry_state.total_attempted(),
        registry_succeeded = registry_state.total_succeeded(),
        registry_failed = registry_failed_lookups,
        resume = resume_run,
        "Starting read-only Base MEV & liquidation evidence collection"
    );

    let mut conn = init_db(&out_db)?;
    if !registry_state.failures.is_empty() {
        persist_registry_failures(
            &conn,
            &started_utc,
            from_block,
            to_block,
            &registry_state.failures,
        )?;
        for f in &registry_state.failures {
            warn!(
                protocol = f.protocol,
                token_a = %f.token_a,
                token_b = %f.token_b,
                params = %f.params,
                error = %f.error,
                "Registry factory lookup failed after retries"
            );
        }
    }

    let mut completed_chunks: HashSet<(String, u64, u64)> = HashSet::new();
    let mut candidate_hashes: BTreeMap<B256, String> = BTreeMap::new();
    let mut already_saved_txs: HashSet<B256> = HashSet::new();

    if resume_run {
        {
            let mut stmt = conn.prepare(
                "SELECT filter_kind, chunk_from, chunk_to FROM scan_checkpoints
                 WHERE from_block = ?1 AND to_block = ?2 AND swap_scope = ?3",
            )?;
            let rows = stmt.query_map(
                params![from_block as i64, to_block as i64, &swap_scope_label],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)? as u64,
                        r.get::<_, i64>(2)? as u64,
                    ))
                },
            )?;
            for r in rows.flatten() {
                completed_chunks.insert(r);
            }
        }
        {
            let mut stmt = conn.prepare(
                "SELECT tx_hash, category FROM scan_candidates
                 WHERE from_block = ?1 AND to_block = ?2 AND swap_scope = ?3",
            )?;
            let rows = stmt.query_map(
                params![from_block as i64, to_block as i64, &swap_scope_label],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )?;
            for (h_str, cat) in rows.flatten() {
                if let Ok(h) = B256::from_str(&h_str) {
                    candidate_hashes.insert(h, cat);
                }
            }
        }
        {
            let mut stmt = conn.prepare(
                "SELECT tx_hash FROM mev_transactions WHERE block_number >= ?1 AND block_number <= ?2",
            )?;
            let rows = stmt.query_map(params![from_block as i64, to_block as i64], |r| {
                r.get::<_, String>(0)
            })?;
            for h_str in rows.flatten() {
                if let Ok(h) = B256::from_str(&h_str) {
                    already_saved_txs.insert(h);
                }
            }
        }
        info!(
            completed_chunks = completed_chunks.len(),
            resumed_candidates = candidate_hashes.len(),
            already_saved = already_saved_txs.len(),
            "Resuming from SQLite checkpoints"
        );
    }

    let mut swap_counts: HashMap<B256, usize> = HashMap::new();
    let mut failed_log_ranges: Vec<String> = Vec::new();
    let mut failed_receipt_lookups = 0_u64;
    let mut missing_blocks = 0_u64;
    let mut incomplete_fee_txs = 0_u64;
    let mut l1_oracle_errors = 0_u64;
    let mut rpc_errors = registry_failed_lookups;
    let mut skipped_txs = 0_u64;
    let mut aave_hist_verified = 0_u64;
    let mut aave_pruned_fallback = 0_u64;
    let mut aave_lookup_failed_latest = 0_u64;
    let mut aave_param_unavailable = 0_u64;

    let mut cur = from_block;
    while cur <= to_block {
        let end = (cur + chunk_blocks - 1).min(to_block);

        if !completed_chunks.contains(&("LIQ".to_string(), cur, end)) {
            let liq_filter = Filter::new()
                .address(aave_pool)
                .event_signature(IAaveV3Pool::LiquidationCall::SIGNATURE_HASH)
                .from_block(cur)
                .to_block(end);
            match retry_rpc_call(|| provider.get_logs(&liq_filter)).await {
                Ok(logs) => {
                    for l in logs {
                        if let Some(h) = l.transaction_hash {
                            candidate_hashes.insert(h, "LIQUIDATION".to_string());
                            let _ = conn.execute(
                                "INSERT OR REPLACE INTO scan_candidates (from_block, to_block, swap_scope, tx_hash, category)
                                 VALUES (?1, ?2, ?3, ?4, 'LIQUIDATION')",
                                params![from_block as i64, to_block as i64, &swap_scope_label, format!("{h:#x}")],
                            );
                        }
                    }
                    let _ = conn.execute(
                        "INSERT OR IGNORE INTO scan_checkpoints (from_block, to_block, swap_scope, filter_kind, chunk_from, chunk_to)
                         VALUES (?1, ?2, ?3, 'LIQ', ?4, ?5)",
                        params![from_block as i64, to_block as i64, &swap_scope_label, cur as i64, end as i64],
                    );
                }
                Err(e) => {
                    rpc_errors += 1;
                    failed_log_ranges.push(format!("Liq:{cur}-{end}"));
                    warn!(cur, end, "get_logs LiquidationCall failed: {e}");
                }
            }
        }

        if !completed_chunks.contains(&("FLASH".to_string(), cur, end)) {
            let fl_filter = Filter::new()
                .address(balancer_vault)
                .event_signature(IBalancerV2Vault::FlashLoan::SIGNATURE_HASH)
                .from_block(cur)
                .to_block(end);
            match retry_rpc_call(|| provider.get_logs(&fl_filter)).await {
                Ok(logs) => {
                    for l in logs {
                        if let Some(h) = l.transaction_hash {
                            candidate_hashes
                                .entry(h)
                                .or_insert_with(|| "FLASHLOAN_ARB".to_string());
                            let _ = conn.execute(
                                "INSERT OR IGNORE INTO scan_candidates (from_block, to_block, swap_scope, tx_hash, category)
                                 VALUES (?1, ?2, ?3, ?4, 'FLASHLOAN_ARB')",
                                params![from_block as i64, to_block as i64, &swap_scope_label, format!("{h:#x}")],
                            );
                        }
                    }
                    let _ = conn.execute(
                        "INSERT OR IGNORE INTO scan_checkpoints (from_block, to_block, swap_scope, filter_kind, chunk_from, chunk_to)
                         VALUES (?1, ?2, ?3, 'FLASH', ?4, ?5)",
                        params![from_block as i64, to_block as i64, &swap_scope_label, cur as i64, end as i64],
                    );
                }
                Err(e) => {
                    rpc_errors += 1;
                    failed_log_ranges.push(format!("Flash:{cur}-{end}"));
                    warn!(cur, end, "get_logs FlashLoan failed: {e}");
                }
            }
        }

        for (sig_idx, sig) in [
            IUniswapV2Pair::Swap::SIGNATURE_HASH,
            IUniswapV3Pool::Swap::SIGNATURE_HASH,
        ]
        .into_iter()
        .enumerate()
        {
            let filter_kind = if sig_idx == 0 { "SWAP_V2" } else { "SWAP_V3" };
            if completed_chunks.contains(&(filter_kind.to_string(), cur, end)) {
                continue;
            }
            let addr_batches: Vec<Vec<Address>> = if use_registry_scope {
                registry_pools.chunks(10).map(|c| c.to_vec()).collect()
            } else {
                vec![Vec::new()]
            };

            let mut all_batches_ok = true;
            for batch in addr_batches {
                let mut sw_filter = Filter::new()
                    .event_signature(sig)
                    .from_block(cur)
                    .to_block(end);
                if !batch.is_empty() {
                    sw_filter = sw_filter.address(batch);
                }
                match retry_rpc_call(|| provider.get_logs(&sw_filter)).await {
                    Ok(logs) => {
                        for l in logs {
                            if let Some(h) = l.transaction_hash {
                                let cnt = swap_counts.entry(h).or_insert(0);
                                *cnt += 1;
                                if *cnt >= 2 {
                                    candidate_hashes
                                        .entry(h)
                                        .or_insert_with(|| "MULTI_SWAP_TX".to_string());
                                    let _ = conn.execute(
                                        "INSERT OR IGNORE INTO scan_candidates (from_block, to_block, swap_scope, tx_hash, category)
                                         VALUES (?1, ?2, ?3, ?4, 'MULTI_SWAP_TX')",
                                        params![from_block as i64, to_block as i64, &swap_scope_label, format!("{h:#x}")],
                                    );
                                }
                            }
                        }
                    }
                    Err(e) => {
                        all_batches_ok = false;
                        rpc_errors += 1;
                        failed_log_ranges.push(format!("Swap:{cur}-{end}"));
                        warn!(cur, end, "get_logs Swap failed: {e}");
                    }
                }
            }
            if all_batches_ok {
                let _ = conn.execute(
                    "INSERT OR IGNORE INTO scan_checkpoints (from_block, to_block, swap_scope, filter_kind, chunk_from, chunk_to)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![from_block as i64, to_block as i64, &swap_scope_label, filter_kind, cur as i64, end as i64],
                );
            }
        }

        cur = end + 1;
    }

    let mut csv_wtr = csv::Writer::from_path(&out_csv)?;
    csv_wtr.write_record([
        "tx_hash",
        "block_number",
        "tx_index",
        "sender",
        "to_addr",
        "category",
        "swap_structure",
        "distinct_pool_count",
        "distinct_pool_addresses",
        "success",
        "gas_used",
        "effective_gas_price_wei",
        "base_fee_wei",
        "priority_fee_wei",
        "reconstructed_l2_fee_wei",
        "actual_l1_fee_wei",
        "estimated_l1_data_fee_wei",
        "l1_fee_method",
        "total_estimated_fee_wei",
        "observed_protocol_events",
        "observed_token_deltas",
        "reconstructed_gross_pnl_status",
        "estimated_net_pnl_status",
        "outcome_classification",
    ])?;

    let mut block_base_fees: HashMap<u64, Option<u64>> = HashMap::new();
    let mut fee_stats_by_cat: BTreeMap<String, CategoryFeeStats> = BTreeMap::new();
    let mut fee_stats_combined = CategoryFeeStats::default();
    let mut classification_counts: HashMap<&'static str, u64> = HashMap::new();
    let mut analyzed = 0_u64;
    let mut resumed_skipped = 0_u64;

    for (tx_hash, category) in candidate_hashes {
        if resume_run && already_saved_txs.contains(&tx_hash) {
            resumed_skipped += 1;
            continue;
        }
        let Ok(Some(receipt)) = retry_rpc_call(|| provider.get_transaction_receipt(tx_hash)).await
        else {
            failed_receipt_lookups += 1;
            skipped_txs += 1;
            continue;
        };
        let Ok(Some(tx_obj)) = retry_rpc_call(|| provider.get_transaction_by_hash(tx_hash)).await
        else {
            failed_receipt_lookups += 1;
            skipped_txs += 1;
            continue;
        };

        // Never use silent defaults for required evidence fields
        let Some((blk_num, tx_idx)) =
            extract_required_receipt_coords(receipt.block_number, receipt.transaction_index)
        else {
            skipped_txs += 1;
            continue;
        };

        let base_fee_opt = match block_base_fees.get(&blk_num) {
            Some(&bf) => bf,
            None => {
                let bf = match retry_rpc_call(|| {
                    provider.get_block_by_number(
                        BlockNumberOrTag::Number(blk_num),
                        BlockTransactionsKind::Hashes,
                    )
                })
                .await
                {
                    Ok(Some(b)) => b.header.base_fee_per_gas,
                    _ => {
                        missing_blocks += 1;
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

        // Check actual OP-Stack receipt `l1Fee` field via raw JSON-RPC receipt first.
        // Only call GasPriceOracle.getL1Fee() when receipt `l1Fee` is unavailable.
        let actual_l1_fee_opt = match retry_rpc_call(|| {
            provider
                .raw_request::<_, serde_json::Value>("eth_getTransactionReceipt".into(), (tx_hash,))
        })
        .await
        {
            Ok(raw_json) => parse_receipt_l1_fee_wei(&raw_json),
            Err(_) => None,
        };

        let oracle_fallback_result: Option<Result<u128, ()>> = if actual_l1_fee_opt.is_none() {
            match retry_rpc_call(|| async {
                oracle
                    .getL1Fee(Bytes::from(tx_obj.input().to_vec()))
                    .block(BlockId::number(blk_num))
                    .call()
                    .await
            })
            .await
            {
                Ok(res) => match res._0.try_into() {
                    Ok(v) => Some(Ok(v)),
                    Err(_) => Some(Err(())),
                },
                Err(_) => Some(Err(())),
            }
        } else {
            None
        };

        let l1_res = resolve_l1_fee_accounting(actual_l1_fee_opt, oracle_fallback_result);
        if l1_res.l1_oracle_error {
            l1_oracle_errors += 1;
        }
        let est_l1_fee_opt = l1_res.estimated_l1_data_fee_wei;
        let l1_method = l1_res.l1_fee_method;
        let l1_for_total = l1_res.l1_for_total;

        let total_fee_opt = match (fee_metrics.l2_fee_wei, l1_for_total) {
            (Some(l2), Some(l1)) => Some(l2.saturating_add(l1)),
            _ => None,
        };

        let success = receipt.status();
        let sender = receipt.from;
        let to_addr = tx_obj.to().unwrap_or(Address::ZERO);

        if fee_metrics.priority_fee_wei.is_none() || l1_res.l1_fee_incomplete {
            incomplete_fee_txs += 1;
        }
        if success {
            if let Some(prio_wei) = fee_metrics.priority_fee_wei {
                let prio_gwei = (prio_wei as f64) / 1e9_f64;
                fee_stats_by_cat
                    .entry(category.clone())
                    .or_default()
                    .record(prio_gwei);
                fee_stats_combined.record(prio_gwei);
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
        let mut swap_pools: BTreeSet<Address> = BTreeSet::new();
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
                swap_pools.insert(log.address());
            } else if IUniswapV3Pool::Swap::decode_log(&log.inner, true).is_ok() {
                v3_swaps += 1;
                swap_pools.insert(log.address());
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

        let swap_structure = classify_swap_structure(v2_swaps, v3_swaps, swap_pools.len());
        let pool_addrs_str = swap_pools
            .iter()
            .map(|a| format!("{a:#x}"))
            .collect::<Vec<_>>()
            .join(";");

        let classification = classify_outcome(success, &deltas, liquidations > 0);
        *classification_counts
            .entry(classification.as_str())
            .or_insert(0) += 1;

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
        let actual_l1_str = actual_l1_fee_opt
            .map(|v| v.to_string())
            .unwrap_or_else(|| "UNAVAILABLE".to_string());
        let est_l1_str = est_l1_fee_opt
            .map(|v| v.to_string())
            .unwrap_or_else(|| "UNAVAILABLE".to_string());
        let total_fee_str = total_fee_opt
            .map(|v| v.to_string())
            .unwrap_or_else(|| "UNAVAILABLE".to_string());

        let db_tx = conn.transaction()?;
        db_tx.execute(
            "INSERT OR REPLACE INTO mev_transactions (
                tx_hash, block_number, tx_index, sender, to_addr, category,
                swap_structure, distinct_pool_count, distinct_pool_addresses,
                success, gas_used, effective_gas_price_wei, base_fee_wei, priority_fee_wei,
                reconstructed_l2_fee_wei, actual_l1_fee_wei, estimated_l1_data_fee_wei,
                l1_fee_method, total_estimated_fee_wei,
                observed_protocol_events, observed_token_deltas,
                reconstructed_gross_pnl_status, estimated_net_pnl_status, outcome_classification
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24)",
            params![
                format!("{tx_hash:#x}"),
                blk_num as i64,
                tx_idx as i64,
                format!("{sender:#x}"),
                format!("{to_addr:#x}"),
                category,
                swap_structure,
                swap_pools.len() as i64,
                pool_addrs_str,
                if success { 1 } else { 0 },
                receipt.gas_used as i64,
                receipt.effective_gas_price.to_string(),
                base_fee_str,
                prio_fee_str,
                l2_fee_str,
                actual_l1_str,
                est_l1_str,
                l1_method,
                total_fee_str,
                events_str,
                delta_summary,
                gross_status,
                net_status,
                classification.as_str(),
            ],
        )?;

        for (col, debt, repay, seized, liquidator, rec_a) in liq_records {
            let historical_res: Result<i64, HistoricalLookupFailure> = match data_provider
                .getReserveConfigurationData(col)
                .block(BlockId::number(blk_num))
                .call()
                .await
            {
                Ok(cfg_res) => cfg_res
                    .liquidationBonus
                    .try_into()
                    .map_err(|_| HistoricalLookupFailure::UnknownCause),
                Err(e) => Err(classify_historical_rpc_error(&e.to_string())),
            };
            let latest_res: Option<Result<i64, ()>> = if historical_res.is_err() {
                Some(
                    match data_provider.getReserveConfigurationData(col).call().await {
                        Ok(cfg_res) => cfg_res.liquidationBonus.try_into().map_err(|_| ()),
                        Err(_) => Err(()),
                    },
                )
            } else {
                None
            };
            let aave_res = resolve_aave_reserve_params(blk_num, historical_res, latest_res);
            match aave_res.reserve_params_status {
                "HISTORICAL_VERIFIED" => aave_hist_verified += 1,
                "PRUNED_LATEST_ONLY" => aave_pruned_fallback += 1,
                "HISTORICAL_LOOKUP_FAILED_LATEST_AVAILABLE" => aave_lookup_failed_latest += 1,
                _ => aave_param_unavailable += 1,
            }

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
                    aave_res.historical_liquidation_bonus_bps,
                    aave_res.latest_fallback_bonus_bps,
                    aave_res.reserve_params_block,
                    aave_res.reserve_params_status,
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
            swap_structure.to_string(),
            swap_pools.len().to_string(),
            pool_addrs_str,
            success.to_string(),
            receipt.gas_used.to_string(),
            receipt.effective_gas_price.to_string(),
            base_fee_str,
            prio_fee_str,
            l2_fee_str,
            actual_l1_str,
            est_l1_str,
            l1_method.to_string(),
            total_fee_str,
            events_str,
            delta_summary,
            gross_status.to_string(),
            net_status.to_string(),
            classification.as_str().to_string(),
        ])?;
        analyzed += 1;
    }
    csv_wtr.flush()?;

    let completeness = compute_completeness_status(
        &failed_log_ranges,
        failed_receipt_lookups,
        missing_blocks,
        incomplete_fee_txs,
        l1_oracle_errors,
        rpc_errors,
        skipped_txs,
        use_registry_scope,
        registry_state.total_attempted(),
        registry_failed_lookups,
    );

    let aave_param_completeness = compute_aave_param_completeness(
        aave_hist_verified,
        aave_lookup_failed_latest,
        aave_pruned_fallback,
        aave_param_unavailable,
    );

    conn.execute(
        "INSERT INTO collection_runs (
            started_utc, from_block, to_block, completeness_status,
            failed_log_ranges, failed_receipt_lookups, missing_blocks,
            incomplete_fee_txs, l1_oracle_errors, rpc_errors, skipped_txs,
            aave_pruned_fallback_count, aave_lookup_failed_latest_count,
            aave_param_unavailable_count, aave_param_completeness, swap_scope,
            registry_completeness_status, registry_attempted_lookups,
            registry_succeeded_lookups, registry_failed_lookups
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
        params![
            started_utc,
            from_block as i64,
            to_block as i64,
            completeness,
            failed_log_ranges.join(","),
            failed_receipt_lookups as i64,
            missing_blocks as i64,
            incomplete_fee_txs as i64,
            l1_oracle_errors as i64,
            rpc_errors as i64,
            skipped_txs as i64,
            aave_pruned_fallback as i64,
            aave_lookup_failed_latest as i64,
            aave_param_unavailable as i64,
            aave_param_completeness,
            &swap_scope_label,
            registry_completeness,
            registry_state.total_attempted() as i64,
            registry_state.total_succeeded() as i64,
            registry_failed_lookups as i64,
        ],
    )?;

    println!("\n=== PHASE 0.2.2 MEV & LIQUIDATION EVIDENCE SUMMARY ===");
    println!("RPC Provider         : {rpc_url}");
    println!("Swap Scope           : {swap_scope_label}");
    println!(
        "Registry Discovery   : {registry_completeness} (attempted={}, succeeded={}, failed={registry_failed_lookups})",
        registry_state.total_attempted(),
        registry_state.total_succeeded()
    );
    for (proto, st) in &registry_state.by_protocol {
        println!(
            "  - {proto:<24} attempted={} succeeded={} failed={}",
            st.attempted, st.succeeded, st.failed
        );
    }
    println!("Completeness Status  : {completeness}");
    println!("Aave Param Status    : {aave_param_completeness} (historical_verified={aave_hist_verified}, lookup_failed_latest={aave_lookup_failed_latest}, confirmed_pruned_latest={aave_pruned_fallback}, unavailable={aave_param_unavailable})");
    if resume_run && resumed_skipped > 0 {
        println!(
            "Resumed Existing Txs : {resumed_skipped} (already persisted in SQLite from prior run)"
        );
    }
    if completeness == "INCOMPLETE" {
        println!("WARNING              : Partial observations only — conclusions suppressed due to RPC/block errors.");
    }
    if aave_lookup_failed_latest > 0 || aave_pruned_fallback > 0 || aave_param_unavailable > 0 {
        println!("NOTICE               : Aave liquidation reserve parameters are NOT historically complete ({aave_param_completeness}).");
    }
    println!("Observation Period   : blocks {from_block}..{to_block}");
    println!("Transactions Saved   : {analyzed} (skipped={skipped_txs}, receipt_errs={failed_receipt_lookups}, missing_blocks={missing_blocks}, l1_oracle_errs={l1_oracle_errors}, rpc_errs={rpc_errors}, fee_unavailable={incomplete_fee_txs})");
    println!("Classifications      : {:?}", classification_counts);
    println!("Priority Fees by Category (valid baseFee only; post-inclusion sequencer fees, NOT mempool bids):");
    for (cat, stats) in &fee_stats_by_cat {
        println!("{}", stats.summary_line(cat));
    }
    println!(
        "{}",
        fee_stats_combined.summary_line("ALL_CANDIDATES_COMBINED")
    );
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
        let decoded_v2 =
            IUniswapV2Pair::Swap::decode_raw_log(v2_raw.topics(), &v2_raw.data, true).unwrap();
        assert_eq!(decoded_v2.amount0In, U256::from(1000_u64));
        assert_eq!(decoded_v2.amount1Out, U256::from(2500_u64));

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
        let decoded_v3 =
            IUniswapV3Pool::Swap::decode_raw_log(v3_raw.topics(), &v3_raw.data, true).unwrap();
        assert_eq!(decoded_v3.amount0, I256::try_from(500_i64).unwrap());
        assert_eq!(decoded_v3.amount1, I256::try_from(-1200_i64).unwrap());
    }

    #[test]
    fn test_missing_base_fee_and_l1_fee_never_fabricate_zero() {
        let missing = compute_fee_metrics(Some(200_000), Some(50_000_000), None);
        assert_eq!(missing.base_fee_wei, None);
        assert_eq!(missing.priority_fee_wei, None);
        assert_eq!(missing.l2_fee_wei, Some(10_000_000_000_000));

        let raw_with_l1 = serde_json::json!({ "l1Fee": "0x2540be400" });
        assert_eq!(parse_receipt_l1_fee_wei(&raw_with_l1), Some(10_000_000_000));

        let raw_missing_l1 = serde_json::json!({ "gasUsed": "0x5208" });
        assert_eq!(parse_receipt_l1_fee_wei(&raw_missing_l1), None);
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
        accumulate_transfer_deltas(
            &mut deltas,
            &entities,
            weth,
            contract,
            pool,
            U256::from(100_u64),
        );
        accumulate_transfer_deltas(
            &mut deltas,
            &entities,
            weth,
            pool,
            contract,
            U256::from(102_u64),
        );

        let label = classify_outcome(true, &deltas, false);
        assert_eq!(label, OutcomeClassification::PositiveSingleTokenDeltaOnly);
        assert_ne!(label.as_str(), "CONFIRMED");
    }

    #[test]
    fn test_phase_0_2_to_0_2_2_migration_preserves_records_and_is_idempotent() {
        let dir = std::env::temp_dir();
        let db = dir.join("cryp_qa_migration_test.db");
        let _ = std::fs::remove_file(&db);

        // Create legacy Phase 0.2 schema (user_version = 0)
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE mev_transactions (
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
                );
                CREATE TABLE aave_liquidations (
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
                );
                INSERT INTO mev_transactions VALUES (
                    '0xlegacy_tx', 70000000, 3, '0xsender', '0xto', 'MULTI_DEX_SWAP', 1, 250000,
                    '50000000', '10000000', '40000000', 2, 0, 0, 'CONFIRMED', '0xweth:100', ''
                );
                INSERT INTO aave_liquidations (
                    tx_hash, block_number, collateral_asset, debt_asset, debt_to_cover,
                    liquidated_collateral, liquidation_bonus_bps, reserve_params_source, liquidator, receive_atoken
                ) VALUES (
                    '0xlegacy_liq', 70000001, '0xcol', '0xdebt', '500', '525', 10500, 'LATEST_FALLBACK', '0xliq', 0
                );",
            )
            .unwrap();
        }

        // Run migration and verify all data + new columns + user_version == 2
        {
            let conn = init_db(db.to_str().unwrap()).unwrap();
            let ver: i32 = conn
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(ver, CURRENT_SCHEMA_VERSION);

            let (cat, outcome, l2_fee): (String, String, String) = conn
                .query_row(
                    "SELECT category, outcome_classification, reconstructed_l2_fee_wei FROM mev_transactions WHERE tx_hash = '0xlegacy_tx'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(cat, "MULTI_SWAP_TX");
            assert_eq!(outcome, "POSITIVE_SINGLE_TOKEN_DELTA_ONLY");
            assert_eq!(l2_fee, "UNAVAILABLE");

            let (hist, latest, status): (Option<i64>, Option<i64>, String) = conn
                .query_row(
                    "SELECT historical_liquidation_bonus_bps, latest_fallback_bonus_bps, reserve_params_status FROM aave_liquidations WHERE tx_hash = '0xlegacy_liq'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(hist, None);
            assert_eq!(latest, Some(10500));
            assert_eq!(status, "HISTORICAL_LOOKUP_FAILED_LATEST_AVAILABLE");
        }

        // Rerun migration to verify idempotency and zero record duplication
        {
            let conn = init_db(db.to_str().unwrap()).unwrap();
            let tx_cnt: i64 = conn
                .query_row("SELECT COUNT(*) FROM mev_transactions", [], |r| r.get(0))
                .unwrap();
            let liq_cnt: i64 = conn
                .query_row("SELECT COUNT(*) FROM aave_liquidations", [], |r| r.get(0))
                .unwrap();
            assert_eq!(tx_cnt, 1);
            assert_eq!(liq_cnt, 1);
        }

        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn test_completeness_status_fails_closed_and_category_stats_stay_separate() {
        assert_eq!(
            compute_completeness_status(&[], 0, 0, 0, 0, 0, 0, false, 0, 0),
            "COMPLETE"
        );
        // Every completeness input tested independently
        assert_eq!(
            compute_completeness_status(&["Swap:1-100".into()], 0, 0, 0, 0, 0, 0, false, 0, 0),
            "INCOMPLETE"
        );
        assert_eq!(
            compute_completeness_status(&[], 1, 0, 0, 0, 0, 0, false, 0, 0),
            "INCOMPLETE"
        );
        assert_eq!(
            compute_completeness_status(&[], 0, 1, 0, 0, 0, 0, false, 0, 0),
            "INCOMPLETE"
        );
        assert_eq!(
            compute_completeness_status(&[], 0, 0, 1, 0, 0, 0, false, 0, 0),
            "INCOMPLETE"
        );
        assert_eq!(
            compute_completeness_status(&[], 0, 0, 0, 1, 0, 0, false, 0, 0),
            "INCOMPLETE"
        );
        assert_eq!(
            compute_completeness_status(&[], 0, 0, 0, 0, 1, 0, false, 0, 0),
            "INCOMPLETE"
        );
        assert_eq!(
            compute_completeness_status(&[], 0, 0, 0, 0, 0, 1, false, 0, 0),
            "INCOMPLETE"
        );
        assert_eq!(
            compute_completeness_status(&[], 0, 0, 0, 0, 0, 0, true, 0, 0),
            "INCOMPLETE"
        );
        assert_eq!(
            compute_completeness_status(&[], 0, 0, 0, 0, 0, 0, true, 1, 1),
            "INCOMPLETE"
        );
        assert_eq!(
            compute_completeness_status(&[], 0, 0, 0, 0, 0, 0, true, 1, 0),
            "COMPLETE"
        );

        // Missing required receipt block/index fields must be rejected
        assert_eq!(extract_required_receipt_coords(None, Some(1)), None);
        assert_eq!(extract_required_receipt_coords(Some(100), None), None);
        assert_eq!(extract_required_receipt_coords(None, None), None);
        assert_eq!(
            extract_required_receipt_coords(Some(100), Some(2)),
            Some((100, 2))
        );

        assert_eq!(
            classify_swap_structure(2, 0, 1),
            "MULTIPLE_SWAP_EVENTS_SAME_POOL"
        );
        assert_eq!(classify_swap_structure(1, 1, 2), "MULTIPLE_DISTINCT_POOLS");

        let mut multi_swap = CategoryFeeStats::default();
        multi_swap.record(0.005);
        multi_swap.record(0.050);
        assert_eq!(multi_swap.samples.len(), 2);
        assert_eq!(multi_swap.low_tip_count, 1);
    }

    #[test]
    fn test_phase_0_2_1_to_0_2_2_migration_preserves_rows_and_is_idempotent() {
        let dir = std::env::temp_dir();
        let db = dir.join("cryp_qa_mev_evidence_0_2_1_mig.db");
        let _ = std::fs::remove_file(&db);

        // Seed authentic Phase 0.2.1 schema (commit 821ba2c, PRAGMA user_version = 0)
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE collection_runs (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    started_utc TEXT NOT NULL,
                    from_block INTEGER NOT NULL,
                    to_block INTEGER NOT NULL,
                    incomplete_ranges TEXT NOT NULL,
                    rpc_errors INTEGER NOT NULL,
                    skipped_txs INTEGER NOT NULL
                );
                CREATE TABLE mev_transactions (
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
                );
                CREATE TABLE aave_liquidations (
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
                );
                INSERT INTO collection_runs (started_utc, from_block, to_block, incomplete_ranges, rpc_errors, skipped_txs)
                VALUES ('1700000000', 71000000, 71000500, 'Swap:71000100-71000199', 1, 2);
                INSERT INTO mev_transactions VALUES (
                    '0x021_tx', 71000050, 4, '0xsender', '0xto', 'MULTI_DEX_SWAP', 1, 210000,
                    '50000000', '10000000', '40000000', '10500000000000', '2000000000000',
                    'Swaps:2,Flash:0,Liq:0', '0xweth:100', 'UNRECONSTRUCTED', 'UNRECONSTRUCTED',
                    'POSITIVE_SINGLE_TOKEN_DELTA_ONLY'
                );
                INSERT INTO aave_liquidations (
                    tx_hash, block_number, collateral_asset, debt_asset, debt_to_cover,
                    liquidated_collateral, historical_liquidation_bonus_bps, latest_fallback_bonus_bps,
                    reserve_params_block, reserve_params_status, liquidator, receive_atoken
                ) VALUES (
                    '0x021_liq', 71000051, '0xcol', '0xdebt', '1000', '1050', 10500, NULL, 71000051,
                    'HISTORICAL_VERIFIED', '0xliq', 0
                );",
            )
            .unwrap();
        }

        {
            let conn = init_db(db.to_str().unwrap()).unwrap();
            let ver: i32 = conn
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(ver, CURRENT_SCHEMA_VERSION);

            let (cat, swap_struct, actual_l1, est_l1, method, total_fee): (
                String,
                String,
                String,
                String,
                String,
                String,
            ) = conn
                .query_row(
                    "SELECT category, swap_structure, actual_l1_fee_wei, estimated_l1_data_fee_wei, l1_fee_method, total_estimated_fee_wei
                     FROM mev_transactions WHERE tx_hash = '0x021_tx'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
                )
                .unwrap();
            assert_eq!(cat, "MULTI_SWAP_TX");
            assert_eq!(swap_struct, "MIGRATED_0_2_1");
            assert_eq!(actual_l1, "UNAVAILABLE");
            assert_eq!(est_l1, "UNAVAILABLE");
            assert_eq!(method, "UNAVAILABLE");
            assert_eq!(total_fee, "UNAVAILABLE");

            let (status, failed_ranges, inc_fee, oracle_errs): (String, String, i64, i64) = conn
                .query_row(
                    "SELECT completeness_status, failed_log_ranges, incomplete_fee_txs, l1_oracle_errors
                     FROM collection_runs WHERE id = 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap();
            assert_eq!(status, "INCOMPLETE");
            assert_eq!(failed_ranges, "Swap:71000100-71000199");
            assert_eq!(inc_fee, 0);
            assert_eq!(oracle_errs, 0);
        }

        // Repeat migration must be idempotent and preserve exact row counts
        {
            let conn = init_db(db.to_str().unwrap()).unwrap();
            let run_cnt: i64 = conn
                .query_row("SELECT COUNT(*) FROM collection_runs", [], |r| r.get(0))
                .unwrap();
            let tx_cnt: i64 = conn
                .query_row("SELECT COUNT(*) FROM mev_transactions", [], |r| r.get(0))
                .unwrap();
            let liq_cnt: i64 = conn
                .query_row("SELECT COUNT(*) FROM aave_liquidations", [], |r| r.get(0))
                .unwrap();
            assert_eq!(run_cnt, 1);
            assert_eq!(tx_cnt, 1);
            assert_eq!(liq_cnt, 1);
        }

        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn test_partially_migrated_schema_completes_safely() {
        let dir = std::env::temp_dir();
        let db = dir.join("cryp_qa_mev_evidence_partial_mig.db");
        let _ = std::fs::remove_file(&db);

        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(
                "PRAGMA user_version = 1;
                CREATE TABLE collection_runs (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    started_utc TEXT NOT NULL,
                    from_block INTEGER NOT NULL,
                    to_block INTEGER NOT NULL,
                    completeness_status TEXT NOT NULL DEFAULT 'INCOMPLETE',
                    rpc_errors INTEGER NOT NULL DEFAULT 0,
                    skipped_txs INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE mev_transactions (
                    tx_hash TEXT PRIMARY KEY,
                    block_number INTEGER NOT NULL,
                    tx_index INTEGER NOT NULL,
                    sender TEXT NOT NULL,
                    to_addr TEXT NOT NULL,
                    category TEXT NOT NULL,
                    swap_structure TEXT NOT NULL DEFAULT 'MIGRATED_0_2_1',
                    success INTEGER NOT NULL,
                    gas_used INTEGER NOT NULL,
                    effective_gas_price_wei TEXT NOT NULL,
                    base_fee_wei TEXT NOT NULL,
                    priority_fee_wei TEXT NOT NULL,
                    reconstructed_l2_fee_wei TEXT NOT NULL,
                    observed_protocol_events TEXT NOT NULL,
                    observed_token_deltas TEXT NOT NULL,
                    reconstructed_gross_pnl_status TEXT NOT NULL,
                    estimated_net_pnl_status TEXT NOT NULL,
                    outcome_classification TEXT NOT NULL
                );
                INSERT INTO collection_runs (started_utc, from_block, to_block) VALUES ('1700000001', 100, 200);",
            )
            .unwrap();
        }

        let conn = init_db(db.to_str().unwrap()).unwrap();
        let ver: i32 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, CURRENT_SCHEMA_VERSION);
        assert!(table_has_column(&conn, "collection_runs", "l1_oracle_errors").unwrap());
        assert!(table_has_column(&conn, "collection_runs", "incomplete_fee_txs").unwrap());
        assert!(table_has_column(&conn, "mev_transactions", "total_estimated_fee_wei").unwrap());

        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn test_csv_export_path_resolution_prevents_silent_overwrite() {
        let default_path = resolve_csv_output_path(None, false, "1700000000", 100, 200).unwrap();
        assert_eq!(default_path, "mev_evidence_1700000000_100_200.csv");

        let dir = std::env::temp_dir();
        let existing = dir.join("cryp_qa_existing_evidence.csv");
        std::fs::write(&existing, "tx_hash\n").unwrap();

        let err = resolve_csv_output_path(
            Some(existing.to_str().unwrap()),
            false,
            "1700000000",
            100,
            200,
        );
        assert!(err.is_err());

        let ok = resolve_csv_output_path(
            Some(existing.to_str().unwrap()),
            true,
            "1700000000",
            100,
            200,
        )
        .unwrap();
        assert_eq!(ok, existing.to_str().unwrap());

        let _ = std::fs::remove_file(&existing);
    }

    #[test]
    fn test_repeated_liquidation_insert_creates_no_duplicates() {
        let dir = std::env::temp_dir();
        let db = dir.join("cryp_qa_mev_evidence_dedup_v2.db");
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

    #[test]
    fn test_l1_fee_fallback_accounting_cases() {
        // 1. Actual receipt fee present, oracle unavailable -> complete, no oracle error
        let r1 = resolve_l1_fee_accounting(Some(12_345), Some(Err(())));
        assert_eq!(r1.l1_fee_method, "RECEIPT_L1_FEE");
        assert_eq!(r1.actual_l1_fee_wei, Some(12_345));
        assert_eq!(r1.estimated_l1_data_fee_wei, None);
        assert!(!r1.l1_oracle_error);
        assert!(!r1.l1_fee_incomplete);
        assert_eq!(
            compute_completeness_status(&[], 0, 0, 0, 0, 0, 0, false, 0, 0),
            "COMPLETE"
        );

        // 2. Actual fee absent, estimate succeeds -> complete and explicitly labelled estimated
        let r2 = resolve_l1_fee_accounting(None, Some(Ok(9_999)));
        assert_eq!(r2.l1_fee_method, "ORACLE_GETL1FEE_CALLDATA_ESTIMATE");
        assert_eq!(r2.actual_l1_fee_wei, None);
        assert_eq!(r2.estimated_l1_data_fee_wei, Some(9_999));
        assert!(!r2.l1_oracle_error);
        assert!(!r2.l1_fee_incomplete);
        assert_eq!(
            compute_completeness_status(&[], 0, 0, 0, 0, 0, 0, false, 0, 0),
            "COMPLETE"
        );

        // 3. Both unavailable -> fee evidence is incomplete
        let r3 = resolve_l1_fee_accounting(None, None);
        assert_eq!(r3.l1_fee_method, "UNAVAILABLE");
        assert_eq!(r3.l1_for_total, None);
        assert!(!r3.l1_oracle_error);
        assert!(r3.l1_fee_incomplete);
        assert_eq!(
            compute_completeness_status(&[], 0, 0, 1, 0, 0, 0, false, 0, 0),
            "INCOMPLETE"
        );

        // 4. Actual fee absent, oracle call fails -> oracle error + incomplete fee -> INCOMPLETE
        let r4 = resolve_l1_fee_accounting(None, Some(Err(())));
        assert_eq!(r4.l1_fee_method, "UNAVAILABLE");
        assert!(r4.l1_oracle_error);
        assert!(r4.l1_fee_incomplete);
        assert_eq!(
            compute_completeness_status(&[], 0, 0, 1, 1, 0, 0, false, 0, 0),
            "INCOMPLETE"
        );
    }

    #[test]
    fn test_aave_historical_param_completeness_cases() {
        // Error classification: only explicit archive-pruned errors count as ConfirmedArchivePruned
        assert_eq!(
            classify_historical_rpc_error("execution error: missing trie node 0xabc"),
            HistoricalLookupFailure::ConfirmedArchivePruned
        );
        assert_eq!(
            classify_historical_rpc_error("429 Too Many Requests / timeout"),
            HistoricalLookupFailure::UnknownCause
        );

        // 1. Historical success -> HISTORICAL_VERIFIED
        let h = resolve_aave_reserve_params(71_000_000, Ok(10500), None);
        assert_eq!(h.reserve_params_status, "HISTORICAL_VERIFIED");
        assert_eq!(h.historical_liquidation_bonus_bps, Some(10500));
        assert_eq!(h.latest_fallback_bonus_bps, None);
        assert_eq!(h.reserve_params_block, Some(71_000_000));
        assert_eq!(
            compute_aave_param_completeness(1, 0, 0, 0),
            "HISTORICALLY_COMPLETE"
        );

        // 2. Historical lookup failure (unknown cause) + latest success -> HISTORICAL_LOOKUP_FAILED_LATEST_AVAILABLE
        let f = resolve_aave_reserve_params(
            71_000_000,
            Err(HistoricalLookupFailure::UnknownCause),
            Some(Ok(10500)),
        );
        assert_eq!(
            f.reserve_params_status,
            "HISTORICAL_LOOKUP_FAILED_LATEST_AVAILABLE"
        );
        assert_eq!(f.historical_liquidation_bonus_bps, None);
        assert_eq!(f.latest_fallback_bonus_bps, Some(10500));
        assert_eq!(f.reserve_params_block, None);
        assert_eq!(
            compute_aave_param_completeness(0, 1, 0, 0),
            "PARTIAL_HISTORICAL_LOOKUP_FAILED_LATEST_AVAILABLE"
        );

        // 3. Confirmed archive-pruned error + latest success -> PRUNED_LATEST_ONLY
        let p = resolve_aave_reserve_params(
            71_000_000,
            Err(HistoricalLookupFailure::ConfirmedArchivePruned),
            Some(Ok(10500)),
        );
        assert_eq!(p.reserve_params_status, "PRUNED_LATEST_ONLY");
        assert_eq!(p.historical_liquidation_bonus_bps, None);
        assert_eq!(p.latest_fallback_bonus_bps, Some(10500));
        assert_eq!(p.reserve_params_block, None);
        assert_eq!(
            compute_aave_param_completeness(0, 0, 1, 0),
            "PARTIAL_CONFIRMED_ARCHIVE_PRUNED"
        );

        // 4. Both lookups unavailable -> UNAVAILABLE
        let u = resolve_aave_reserve_params(
            71_000_000,
            Err(HistoricalLookupFailure::UnknownCause),
            Some(Err(())),
        );
        assert_eq!(u.reserve_params_status, "UNAVAILABLE");
        assert_eq!(u.historical_liquidation_bonus_bps, None);
        assert_eq!(u.latest_fallback_bonus_bps, None);
        assert_eq!(u.reserve_params_block, None);
        assert_eq!(
            compute_aave_param_completeness(1, 1, 1, 1),
            "INCOMPLETE_UNAVAILABLE"
        );

        // 5. No liquidations observed
        assert_eq!(
            compute_aave_param_completeness(0, 0, 0, 0),
            "NO_LIQUIDATIONS_OBSERVED"
        );
    }

    #[test]
    fn test_pre_v5_pruned_latest_only_rows_reclassified_to_neutral() {
        let dir = std::env::temp_dir();
        let db = dir.join("cryp_qa_mev_evidence_v4_to_v5_mig.db");
        let _ = std::fs::remove_file(&db);

        // Seed a v3/v4 DB that contains unverified `PRUNED_LATEST_ONLY` rows
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(
                "PRAGMA user_version = 3;
                CREATE TABLE collection_runs (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    started_utc TEXT NOT NULL,
                    from_block INTEGER NOT NULL,
                    to_block INTEGER NOT NULL,
                    completeness_status TEXT NOT NULL DEFAULT 'INCOMPLETE',
                    failed_log_ranges TEXT NOT NULL DEFAULT '',
                    failed_receipt_lookups INTEGER NOT NULL DEFAULT 0,
                    missing_blocks INTEGER NOT NULL DEFAULT 0,
                    incomplete_fee_txs INTEGER NOT NULL DEFAULT 0,
                    l1_oracle_errors INTEGER NOT NULL DEFAULT 0,
                    rpc_errors INTEGER NOT NULL DEFAULT 0,
                    skipped_txs INTEGER NOT NULL DEFAULT 0,
                    aave_pruned_fallback_count INTEGER NOT NULL DEFAULT 0,
                    aave_param_unavailable_count INTEGER NOT NULL DEFAULT 0,
                    aave_param_completeness TEXT NOT NULL DEFAULT 'NO_LIQUIDATIONS_OBSERVED'
                );
                CREATE TABLE mev_transactions (
                    tx_hash TEXT PRIMARY KEY,
                    block_number INTEGER NOT NULL,
                    tx_index INTEGER NOT NULL,
                    sender TEXT NOT NULL,
                    to_addr TEXT NOT NULL,
                    category TEXT NOT NULL,
                    swap_structure TEXT NOT NULL DEFAULT 'UNKNOWN',
                    distinct_pool_count INTEGER NOT NULL DEFAULT 0,
                    distinct_pool_addresses TEXT NOT NULL DEFAULT '',
                    success INTEGER NOT NULL,
                    gas_used INTEGER NOT NULL,
                    effective_gas_price_wei TEXT NOT NULL,
                    base_fee_wei TEXT NOT NULL,
                    priority_fee_wei TEXT NOT NULL,
                    reconstructed_l2_fee_wei TEXT NOT NULL,
                    actual_l1_fee_wei TEXT NOT NULL DEFAULT 'UNAVAILABLE',
                    estimated_l1_data_fee_wei TEXT NOT NULL DEFAULT 'UNAVAILABLE',
                    l1_fee_method TEXT NOT NULL DEFAULT 'UNAVAILABLE',
                    total_estimated_fee_wei TEXT NOT NULL DEFAULT 'UNAVAILABLE',
                    observed_protocol_events TEXT NOT NULL,
                    observed_token_deltas TEXT NOT NULL,
                    reconstructed_gross_pnl_status TEXT NOT NULL,
                    estimated_net_pnl_status TEXT NOT NULL,
                    outcome_classification TEXT NOT NULL
                );
                CREATE TABLE aave_liquidations (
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
                );
                INSERT INTO collection_runs (
                    started_utc, from_block, to_block, completeness_status,
                    aave_pruned_fallback_count, aave_param_completeness
                ) VALUES ('1700000002', 71000000, 71000499, 'COMPLETE', 2, 'PARTIAL_PRUNED_LATEST_ONLY');
                INSERT INTO aave_liquidations (
                    tx_hash, block_number, collateral_asset, debt_asset, debt_to_cover,
                    liquidated_collateral, historical_liquidation_bonus_bps, latest_fallback_bonus_bps,
                    reserve_params_block, reserve_params_status, liquidator, receive_atoken
                ) VALUES (
                    '0xv3_liq', 71000010, '0xcol', '0xdebt', '500', '525', NULL, 10500,
                    NULL, 'PRUNED_LATEST_ONLY', '0xliq', 0
                );",
            )
            .unwrap();
        }

        // Migrate to v5: pre-v5 PRUNED_LATEST_ONLY must be reclassified neutrally
        {
            let conn = init_db(db.to_str().unwrap()).unwrap();
            let ver: i32 = conn
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(ver, CURRENT_SCHEMA_VERSION);

            let status: String = conn
                .query_row(
                    "SELECT reserve_params_status FROM aave_liquidations WHERE tx_hash = '0xv3_liq'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(status, "HISTORICAL_LOOKUP_FAILED_LATEST_AVAILABLE");

            let (pruned_cnt, failed_cnt, param_comp): (i64, i64, String) = conn
                .query_row(
                    "SELECT aave_pruned_fallback_count, aave_lookup_failed_latest_count, aave_param_completeness FROM collection_runs WHERE id = 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(pruned_cnt, 0);
            assert_eq!(failed_cnt, 2);
            assert_eq!(
                param_comp,
                "PARTIAL_HISTORICAL_LOOKUP_FAILED_LATEST_AVAILABLE"
            );

            // A genuine v5-confirmed PRUNED_LATEST_ONLY row inserted afterward must remain untouched on re-init
            conn.execute(
                "INSERT INTO aave_liquidations (
                    tx_hash, block_number, collateral_asset, debt_asset, debt_to_cover,
                    liquidated_collateral, historical_liquidation_bonus_bps, latest_fallback_bonus_bps,
                    reserve_params_block, reserve_params_status, liquidator, receive_atoken
                ) VALUES (
                    '0xv5_confirmed_pruned', 71000020, '0xcol', '0xdebt', '500', '525', NULL, 10500,
                    NULL, 'PRUNED_LATEST_ONLY', '0xliq2', 0
                )",
                [],
            )
            .unwrap();
        }

        {
            let conn = init_db(db.to_str().unwrap()).unwrap();
            let v5_status: String = conn
                .query_row(
                    "SELECT reserve_params_status FROM aave_liquidations WHERE tx_hash = '0xv5_confirmed_pruned'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(v5_status, "PRUNED_LATEST_ONLY");
        }

        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn test_retryable_rpc_error_and_checkpoint_tables() {
        assert!(is_retryable_rpc_error(
            "HTTP error 429: request limit reached"
        ));
        assert!(is_retryable_rpc_error(
            "You reached Public endpoint rate limit"
        ));
        assert!(is_retryable_rpc_error("request timed out"));
        assert!(!is_retryable_rpc_error(
            "error code -32701: Please specify an address in your request"
        ));
        assert!(!is_retryable_rpc_error("missing trie node 0x123"));

        let dir = std::env::temp_dir();
        let db = dir.join("cryp_qa_mev_evidence_checkpoints.db");
        let _ = std::fs::remove_file(&db);

        let conn = init_db(db.to_str().unwrap()).unwrap();
        assert!(table_exists(&conn, "scan_checkpoints"));
        assert!(table_exists(&conn, "scan_candidates"));
        assert!(table_has_column(&conn, "collection_runs", "swap_scope").unwrap());

        conn.execute(
            "INSERT OR IGNORE INTO scan_checkpoints (from_block, to_block, swap_scope, filter_kind, chunk_from, chunk_to)
             VALUES (100, 599, 'ALL_POOLS_UNCONSTRAINED', 'LIQ', 100, 199)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO scan_checkpoints (from_block, to_block, swap_scope, filter_kind, chunk_from, chunk_to)
             VALUES (100, 599, 'ALL_POOLS_UNCONSTRAINED', 'LIQ', 100, 199)",
            [],
        )
        .unwrap();
        let cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM scan_checkpoints", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cnt, 1);

        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn test_registry_discovery_completeness_and_persistence() {
        let weth = Address::from_str("0x4200000000000000000000000000000000000006").unwrap();
        let usdc = Address::from_str("0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913").unwrap();
        let pool_1 = Address::from_str("0x88a43bbdf9d098eec7bceda4e2494615dfd9bb9c").unwrap();

        // Case A: Successful zero-address responses (valid no-pool) + deduplicated nonzero responses -> COMPLETE
        let mut clean = RegistryDiscoveryState::default();
        clean.record_result("Uniswap V2", weth, usdc, "none", Ok(pool_1));
        clean.record_result("Uniswap V2", usdc, weth, "none", Ok(pool_1)); // duplicate nonzero
        clean.record_result("Aerodrome V2", weth, usdc, "stable=true", Ok(Address::ZERO)); // valid no-pool
        clean.record_result("Uniswap V3", weth, usdc, "fee=500", Ok(Address::ZERO));
        clean.record_result(
            "Aerodrome Slipstream CL",
            weth,
            usdc,
            "tickSpacing=100",
            Ok(Address::ZERO),
        );

        assert_eq!(clean.total_attempted(), 5);
        assert_eq!(clean.total_succeeded(), 5);
        assert_eq!(clean.total_failed(), 0);
        assert_eq!(clean.pools.len(), 1); // deduplicated, zero-address excluded
        assert_eq!(clean.completeness_status(true), "COMPLETE");
        assert_eq!(clean.completeness_status(false), "NOT_APPLICABLE");

        // Case B: Any failed factory lookup prevents registry completeness AND overall COMPLETE
        let mut failed = RegistryDiscoveryState::default();
        failed.record_result("Uniswap V2", weth, usdc, "none", Ok(pool_1));
        failed.record_result(
            "Aerodrome Slipstream CL",
            weth,
            usdc,
            "tickSpacing=100",
            Err("HTTP 429 rate limit".to_string()),
        );
        assert_eq!(failed.total_attempted(), 2);
        assert_eq!(failed.total_succeeded(), 1);
        assert_eq!(failed.total_failed(), 1);
        assert_eq!(failed.completeness_status(true), "INCOMPLETE");
        assert_eq!(
            compute_completeness_status(
                &[],
                0,
                0,
                0,
                0,
                0,
                0,
                true,
                failed.total_attempted(),
                failed.total_failed(),
            ),
            "INCOMPLETE"
        );

        // Case C: Persist registry discovery failures & verify visibility in SQLite (plus v6->v7 preservation)
        let dir = std::env::temp_dir();
        let db = dir.join("cryp_qa_mev_evidence_registry_failures.db");
        let _ = std::fs::remove_file(&db);

        let conn = init_db(db.to_str().unwrap()).unwrap();
        assert!(table_exists(&conn, "registry_discovery_failures"));
        assert!(
            table_has_column(&conn, "collection_runs", "registry_completeness_status").unwrap()
        );
        assert!(table_has_column(&conn, "collection_runs", "registry_failed_lookups").unwrap());

        persist_registry_failures(&conn, "1700000100", 1000, 1499, &failed.failures).unwrap();
        let (proto, params_col, err_msg): (String, String, String) = conn
            .query_row(
                "SELECT protocol, params, error_message FROM registry_discovery_failures WHERE run_started_utc = '1700000100'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(proto, "Aerodrome Slipstream CL");
        assert_eq!(params_col, "tickSpacing=100");
        assert!(err_msg.contains("429"));

        // Case D: Zero attempted lookups in registry mode -> BOTH registry and overall completeness are INCOMPLETE
        let empty_reg = RegistryDiscoveryState::default();
        assert_eq!(empty_reg.total_attempted(), 0);
        assert_eq!(empty_reg.total_failed(), 0);
        assert_eq!(empty_reg.completeness_status(true), "INCOMPLETE");
        assert_eq!(
            compute_completeness_status(
                &[],
                0,
                0,
                0,
                0,
                0,
                0,
                true,
                empty_reg.total_attempted(),
                empty_reg.total_failed(),
            ),
            "INCOMPLETE"
        );

        let _ = std::fs::remove_file(&db);
    }
}
