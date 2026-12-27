use alloy::eips::BlockId;
use alloy::primitives::{Address, Bytes, B256, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::rpc::types::Filter;
use alloy::sol;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use shared::config::redact_url_credentials;
use shared::historical_replay::{
    compute_dataset_hash, quote_v2_constant_product_out,
    replay_historical_dataset_with_route_loans, summarize_replay_report_with_window,
    BlockFinancingEvidence, FinancingFeeEvidence, HistoricalReplayDataset, InitialPoolSnapshot,
    QuoteProvenanceSource, RecordedBlockData, RecordedPairQuote, ReplayCostAssumptions,
    ReplayRouteSpec, ResearchSummary,
};
use shared::local_quoter::{
    quote_pool_local, validate_local_quote_against_rpc, LocalPoolParams, LocalQuoteParityReport,
};
use shared::opportunity_verifier::{quote_leg_at_block, VerificationPolicy, VerifiedSwapLeg};
use shared::pool_state::{
    compare_pool_states, decode_pool_log, fetch_pool_state_at_block, IAerodromeCLPoolState,
    IAerodromeV2PoolState, IUniswapV2PairState, IUniswapV3PoolState, PoolId, PoolLogEvent,
    PoolProtocol, PoolStateStore, ProtocolPoolState, TickMapCompleteness,
};
use shared::rpc_batch::{
    verify_leg_pool_deployment_cached, AdaptiveBatchScheduler, BatchBenchmarkStats, BatchRpcConfig,
    DeploymentCacheStats, DeploymentIdentityCache,
};
use shared::tx_cost::{CostSource, IGasPriceOracleCost, BASE_GAS_PRICE_ORACLE_ADDRESS};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use tracing::{info, warn};

const BASE_CHAIN_ID: u64 = 8453;
const DEFAULT_RPC_URL: &str = "https://base-rpc.publicnode.com";
const BALANCER_V2_VAULT: &str = "0xBA12222222228d8Ba445958a75a0704d566BF2C8";
const WETH_BASE: &str = "0x4200000000000000000000000000000000000006";
const USDC_BASE: &str = "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913";

const UNI_V2_ROUTER: &str = "0x4752ba5DBc23f44D87826276BF6Fd6b1C372aD24";
const UNI_V2_FACTORY: &str = "0x8909Dc15e40173Ff4699343b6eB8132c65e18eC6";

const AERO_V2_ROUTER: &str = "0xcF77a3Ba9A5CA399B7c97c74d54e5b1Beb874E43";
const AERO_V2_FACTORY: &str = "0x420DD381b31aEf6683db6B902084cB0FFECe40Da";

const UNI_V3_QUOTER_V2: &str = "0x3d4e44Eb1374240CE5F1B871ab261CD16335B76a";
const UNI_V3_FACTORY: &str = "0x33128a8fc17869897dce68ed026d694621f6fdfd";

const AERO_CL_QUOTER: &str = "0x254cF9E1E6e233aa1AC962CB9B05b2cfeAaE15b0";
const AERO_CL_FACTORY: &str = "0x5e7bb104d84c7cb9b682aac2f3d509f5f406809a";

const MIN_V2_WETH_RESERVE_WEI: u128 = 50_000_000_000_000_000; // 0.05 WETH
const MIN_V2_USDC_RESERVE_RAW: u128 = 100_000_000; // 100 USDC

sol! {
    #[sol(rpc)]
    interface IBalancerVaultResearch {
        function getProtocolFeesCollector() external view returns (address);
    }

    #[sol(rpc)]
    interface IProtocolFeesCollectorResearch {
        function getFlashLoanFeePercentage() external view returns (uint256);
    }

    #[sol(rpc)]
    interface IUniV2FactoryResearch {
        function getPair(address tokenA, address tokenB) external view returns (address pair);
    }

    #[sol(rpc)]
    interface IAeroV2FactoryResearch {
        function getPool(address tokenA, address tokenB, bool stable) external view returns (address pool);
        function getFee(address pool, bool stable) external view returns (uint256);
    }

    #[sol(rpc)]
    interface IAeroClPoolFeeResearch {
        function fee() external view returns (uint24);
    }

    #[sol(rpc)]
    interface IUniV3FactoryResearch {
        function getPool(address tokenA, address tokenB, uint24 fee) external view returns (address pool);
    }

    #[sol(rpc)]
    interface IAeroClFactoryResearch {
        function getPool(address tokenA, address tokenB, int24 tickSpacing) external view returns (address pool);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CliArgs {
    rpc_url: String,
    from_block: Option<u64>,
    to_block: Option<u64>,
    blocks: u64,
    pace_ms: u64,
    max_retries: usize,
    chunk_size: u64,
    window_blocks: u64,
    checkpoint_dir: Option<PathBuf>,
    resume: bool,
    allow_extend_range: bool,
    dataset_out: Option<PathBuf>,
    summary_out: Option<PathBuf>,
    smoke_benchmark: bool,
    benchmark_out: Option<PathBuf>,
    audit_candidates_out: Option<PathBuf>,
}

fn parse_cli_args<I, S>(args: I) -> Result<CliArgs>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut rpc_url = std::env::var("RPC_URL").unwrap_or_else(|_| DEFAULT_RPC_URL.to_string());
    let mut from_block = None;
    let mut to_block = None;
    let mut blocks = 10_u64;
    let mut pace_ms = 100_u64;
    let mut max_retries = 4_usize;
    let mut chunk_size = 10_u64;
    let mut window_blocks = 25_u64;
    let mut checkpoint_dir = None;
    let mut resume = false;
    let mut allow_extend_range = false;
    let mut dataset_out = None;
    let mut summary_out = None;
    let mut smoke_benchmark = false;
    let mut benchmark_out = None;
    let mut audit_candidates_out = None;

    let items: Vec<String> = args.into_iter().map(|s| s.as_ref().to_string()).collect();
    let mut i = 1;
    while i < items.len() {
        match items[i].as_str() {
            "--rpc-url" => {
                i += 1;
                rpc_url = items.get(i).context("--rpc-url requires a value")?.clone();
            }
            "--from-block" => {
                i += 1;
                from_block = Some(
                    items
                        .get(i)
                        .context("--from-block requires a value")?
                        .parse()?,
                );
            }
            "--to-block" => {
                i += 1;
                to_block = Some(
                    items
                        .get(i)
                        .context("--to-block requires a value")?
                        .parse()?,
                );
            }
            "--blocks" => {
                i += 1;
                blocks = items.get(i).context("--blocks requires a value")?.parse()?;
            }
            "--pace-ms" => {
                i += 1;
                pace_ms = items
                    .get(i)
                    .context("--pace-ms requires a value")?
                    .parse()?;
            }
            "--max-retries" => {
                i += 1;
                max_retries = items
                    .get(i)
                    .context("--max-retries requires a value")?
                    .parse()?;
            }
            "--chunk-size" => {
                i += 1;
                chunk_size = items
                    .get(i)
                    .context("--chunk-size requires a value")?
                    .parse()?;
            }
            "--window-blocks" => {
                i += 1;
                window_blocks = items
                    .get(i)
                    .context("--window-blocks requires a value")?
                    .parse()?;
            }
            "--checkpoint-dir" => {
                i += 1;
                checkpoint_dir = Some(PathBuf::from(
                    items.get(i).context("--checkpoint-dir requires a path")?,
                ));
            }
            "--resume" => {
                resume = true;
            }
            "--allow-extend-range" => {
                allow_extend_range = true;
            }
            "--dataset-out" => {
                i += 1;
                dataset_out = Some(PathBuf::from(
                    items.get(i).context("--dataset-out requires a path")?,
                ));
            }
            "--summary-out" => {
                i += 1;
                summary_out = Some(PathBuf::from(
                    items.get(i).context("--summary-out requires a path")?,
                ));
            }
            "--smoke-benchmark" => {
                smoke_benchmark = true;
            }
            "--benchmark-out" => {
                i += 1;
                benchmark_out = Some(PathBuf::from(
                    items.get(i).context("--benchmark-out requires a path")?,
                ));
            }
            "--audit-candidates-out" => {
                i += 1;
                audit_candidates_out = Some(PathBuf::from(
                    items
                        .get(i)
                        .context("--audit-candidates-out requires a path")?,
                ));
            }
            other => bail!("Unknown argument '{other}'"),
        }
        i += 1;
    }

    if let (Some(f), Some(t)) = (from_block, to_block) {
        if t <= f {
            bail!("--to-block ({t}) must be strictly greater than --from-block ({f})");
        }
    }

    Ok(CliArgs {
        rpc_url,
        from_block,
        to_block,
        blocks: blocks.max(2),
        pace_ms,
        max_retries,
        chunk_size: chunk_size.max(1),
        window_blocks: window_blocks.max(1),
        checkpoint_dir,
        resume,
        allow_extend_range,
        dataset_out,
        summary_out,
        smoke_benchmark,
        benchmark_out,
        audit_candidates_out,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct DiscoveredPoolEntry {
    label: String,
    pool_id: PoolId,
    leg: VerifiedSwapLeg,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ExcludedPoolRecord {
    protocol: String,
    descriptor: String,
    pool: Option<Address>,
    reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RouteRegistryReport {
    chain_id: u64,
    baseline_block: u64,
    attempted_factory_lookups: usize,
    failed_factory_lookups: usize,
    factory_lookup_complete: bool,
    discovered_nonzero_pools: usize,
    identity_validation_passed: usize,
    identity_validation_failed: usize,
    identity_validation_complete: bool,
    baseline_state_fetch_passed: usize,
    baseline_state_fetch_failed: usize,
    baseline_state_fetch_complete: bool,
    liquidity_and_tick_validation_passed: usize,
    liquidity_and_tick_validation_excluded: usize,
    registry_fully_complete: bool,
    validated_pools: Vec<DiscoveredPoolEntry>,
    excluded_pools: Vec<ExcludedPoolRecord>,
    total_routes: usize,
    weth_borrowed_routes: usize,
    usdc_borrowed_routes: usize,
}

const CHECKPOINT_SCHEMA_VERSION: u32 = 2;
const ROUTE_GENERATION_VERSION: &str = "phase_0_8_0_1_3_weth_usdc_bidirectional_v1";
const QUOTE_COLLECTION_POLICY_VERSION: &str = "exact_block_quoter_plus_local_v2_v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CollectionCompletenessReport {
    requested_from_block: u64,
    requested_to_block: u64,
    expected_execution_blocks: usize,
    collected_execution_blocks: usize,
    missing_blocks: BTreeMap<u64, String>,
    resumed_from_checkpoint: bool,
    block_collection_complete: bool,
    registry_fully_complete: bool,
    quote_attempts_complete: bool,
    all_route_legs_evaluated: bool,
    overall_dataset_complete: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct QuoteCoverageBucket {
    expected_quote_evaluations: usize,
    attempted_quote_evaluations: usize,
    successful_exact_block_rpc_quotes: usize,
    successful_local_state_quotes: usize,
    failed_quotes: usize,
    missing_quotes: usize,
    skipped_dependency_quotes: usize,
    quote_attempt_success_rate: shared::historical_replay::RateWithDenominator,
    total_route_leg_completion_rate: shared::historical_replay::RateWithDenominator,
    rpc_only_coverage_rate: shared::historical_replay::RateWithDenominator,
}

impl QuoteCoverageBucket {
    fn finalize(&mut self) {
        let total_successful = self
            .successful_exact_block_rpc_quotes
            .saturating_add(self.successful_local_state_quotes);
        self.quote_attempt_success_rate =
            shared::historical_replay::RateWithDenominator::from_counts(
                total_successful,
                self.attempted_quote_evaluations,
                self.failed_quotes,
            );
        let non_successful_total = self
            .failed_quotes
            .saturating_add(self.missing_quotes)
            .saturating_add(self.skipped_dependency_quotes);
        self.total_route_leg_completion_rate =
            shared::historical_replay::RateWithDenominator::from_counts(
                total_successful,
                self.expected_quote_evaluations,
                non_successful_total,
            );
        let non_rpc = self
            .expected_quote_evaluations
            .saturating_sub(self.successful_exact_block_rpc_quotes);
        self.rpc_only_coverage_rate = shared::historical_replay::RateWithDenominator::from_counts(
            self.successful_exact_block_rpc_quotes,
            self.expected_quote_evaluations,
            non_rpc,
        );
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct QuoteCoverageReport {
    expected_quote_evaluations: usize,
    attempted_quote_evaluations: usize,
    successful_exact_block_rpc_quotes: usize,
    successful_local_state_quotes: usize,
    failed_quotes: usize,
    missing_quotes: usize,
    skipped_dependency_quotes: usize,
    quote_attempt_success_rate: shared::historical_replay::RateWithDenominator,
    total_route_leg_completion_rate: shared::historical_replay::RateWithDenominator,
    rpc_only_coverage_rate: shared::historical_replay::RateWithDenominator,
    by_protocol: BTreeMap<String, QuoteCoverageBucket>,
    by_borrow_direction: BTreeMap<String, QuoteCoverageBucket>,
    by_route: BTreeMap<String, QuoteCoverageBucket>,
    by_loan_size: BTreeMap<String, QuoteCoverageBucket>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CollectionConfigSnapshot {
    checkpoint_schema_version: u32,
    route_generation_version: String,
    quote_collection_policy_version: String,
    chain_id: u64,
    weth_address: String,
    usdc_address: String,
    balancer_vault: String,
    uniswap_v2_factory: String,
    uniswap_v2_router: String,
    aerodrome_v2_factory: String,
    aerodrome_v2_router: String,
    aerodrome_v2_stable_flags: Vec<bool>,
    uniswap_v3_factory: String,
    uniswap_v3_quoter: String,
    uniswap_v3_fee_tiers: Vec<u32>,
    aerodrome_cl_factory: String,
    aerodrome_cl_quoter: String,
    aerodrome_cl_tick_spacings: Vec<i32>,
    weth_loan_sizes_wei: Vec<u128>,
    usdc_loan_sizes_raw: Vec<u128>,
    min_v2_weth_reserve_wei: u128,
    min_v2_usdc_reserve_raw: u128,
    config_fingerprint: B256,
}

impl CollectionConfigSnapshot {
    fn compute_fingerprint(&self) -> B256 {
        #[derive(Serialize)]
        struct FingerprintPayload<'a> {
            checkpoint_schema_version: u32,
            route_generation_version: &'a str,
            quote_collection_policy_version: &'a str,
            chain_id: u64,
            weth_address: &'a str,
            usdc_address: &'a str,
            balancer_vault: &'a str,
            uniswap_v2_factory: &'a str,
            uniswap_v2_router: &'a str,
            aerodrome_v2_factory: &'a str,
            aerodrome_v2_router: &'a str,
            aerodrome_v2_stable_flags: &'a [bool],
            uniswap_v3_factory: &'a str,
            uniswap_v3_quoter: &'a str,
            uniswap_v3_fee_tiers: &'a [u32],
            aerodrome_cl_factory: &'a str,
            aerodrome_cl_quoter: &'a str,
            aerodrome_cl_tick_spacings: &'a [i32],
            weth_loan_sizes_wei: &'a [u128],
            usdc_loan_sizes_raw: &'a [u128],
            min_v2_weth_reserve_wei: u128,
            min_v2_usdc_reserve_raw: u128,
        }
        let payload = FingerprintPayload {
            checkpoint_schema_version: self.checkpoint_schema_version,
            route_generation_version: &self.route_generation_version,
            quote_collection_policy_version: &self.quote_collection_policy_version,
            chain_id: self.chain_id,
            weth_address: &self.weth_address,
            usdc_address: &self.usdc_address,
            balancer_vault: &self.balancer_vault,
            uniswap_v2_factory: &self.uniswap_v2_factory,
            uniswap_v2_router: &self.uniswap_v2_router,
            aerodrome_v2_factory: &self.aerodrome_v2_factory,
            aerodrome_v2_router: &self.aerodrome_v2_router,
            aerodrome_v2_stable_flags: &self.aerodrome_v2_stable_flags,
            uniswap_v3_factory: &self.uniswap_v3_factory,
            uniswap_v3_quoter: &self.uniswap_v3_quoter,
            uniswap_v3_fee_tiers: &self.uniswap_v3_fee_tiers,
            aerodrome_cl_factory: &self.aerodrome_cl_factory,
            aerodrome_cl_quoter: &self.aerodrome_cl_quoter,
            aerodrome_cl_tick_spacings: &self.aerodrome_cl_tick_spacings,
            weth_loan_sizes_wei: &self.weth_loan_sizes_wei,
            usdc_loan_sizes_raw: &self.usdc_loan_sizes_raw,
            min_v2_weth_reserve_wei: self.min_v2_weth_reserve_wei,
            min_v2_usdc_reserve_raw: self.min_v2_usdc_reserve_raw,
        };
        let bytes = serde_json::to_vec(&payload).expect("serializable config");
        alloy::primitives::keccak256(&bytes)
    }

    fn current() -> Self {
        let mut cfg = Self {
            checkpoint_schema_version: CHECKPOINT_SCHEMA_VERSION,
            route_generation_version: ROUTE_GENERATION_VERSION.to_string(),
            quote_collection_policy_version: QUOTE_COLLECTION_POLICY_VERSION.to_string(),
            chain_id: BASE_CHAIN_ID,
            weth_address: WETH_BASE.to_string(),
            usdc_address: USDC_BASE.to_string(),
            balancer_vault: BALANCER_V2_VAULT.to_string(),
            uniswap_v2_factory: UNI_V2_FACTORY.to_string(),
            uniswap_v2_router: UNI_V2_ROUTER.to_string(),
            aerodrome_v2_factory: AERO_V2_FACTORY.to_string(),
            aerodrome_v2_router: AERO_V2_ROUTER.to_string(),
            aerodrome_v2_stable_flags: vec![false, true],
            uniswap_v3_factory: UNI_V3_FACTORY.to_string(),
            uniswap_v3_quoter: UNI_V3_QUOTER_V2.to_string(),
            uniswap_v3_fee_tiers: vec![100, 500, 3000, 10000],
            aerodrome_cl_factory: AERO_CL_FACTORY.to_string(),
            aerodrome_cl_quoter: AERO_CL_QUOTER.to_string(),
            aerodrome_cl_tick_spacings: vec![1, 50, 100, 200, 2000],
            weth_loan_sizes_wei: vec![
                10_000_000_000_000_000,
                50_000_000_000_000_000,
                100_000_000_000_000_000,
                500_000_000_000_000_000,
            ],
            usdc_loan_sizes_raw: vec![25_000_000, 100_000_000, 500_000_000, 1_500_000_000],
            min_v2_weth_reserve_wei: MIN_V2_WETH_RESERVE_WEI,
            min_v2_usdc_reserve_raw: MIN_V2_USDC_RESERVE_RAW,
            config_fingerprint: B256::ZERO,
        };
        cfg.config_fingerprint = cfg.compute_fingerprint();
        cfg
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CheckpointBaseline {
    chain_id: u64,
    baseline_block: u64,
    baseline_block_hash: B256,
    requested_to_block: u64,
    collection_config: CollectionConfigSnapshot,
    initial_pools: Vec<InitialPoolSnapshot>,
    registry_report: RouteRegistryReport,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ResearchArtifact {
    dataset_hash: B256,
    replay_manifest_hash: B256,
    collection_completeness: CollectionCompletenessReport,
    quote_coverage: QuoteCoverageReport,
    route_registry: RouteRegistryReport,
    summary: ResearchSummary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RpcErrorClass {
    EvmExecutionRevert,
    RateLimited,
    ServerFailure,
    NetworkTimeoutOrConnection,
    MalformedResponse,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RpcErrorDetails {
    class: RpcErrorClass,
    json_rpc_code: Option<i64>,
    http_status: Option<u16>,
    message: String,
}

fn classify_rpc_error_payload(code: i64, message: &str) -> RpcErrorDetails {
    let class = if code == 3 {
        RpcErrorClass::EvmExecutionRevert
    } else if code == 429 || code == -32005 || code == -32016 {
        RpcErrorClass::RateLimited
    } else if code == -32603 {
        RpcErrorClass::ServerFailure
    } else {
        // Ambiguous provider-specific codes (e.g. -32000..-32099) remain Unknown
        // even if message contains "execution reverted".
        RpcErrorClass::Unknown
    };
    RpcErrorDetails {
        class,
        json_rpc_code: Some(code),
        http_status: None,
        message: message.to_string(),
    }
}

fn classify_transport_rpc_error(
    rpc_err: &alloy::transports::RpcError<alloy::transports::TransportErrorKind>,
) -> RpcErrorDetails {
    match rpc_err {
        alloy::transports::RpcError::ErrorResp(payload) => {
            classify_rpc_error_payload(payload.code, &payload.message)
        }
        alloy::transports::RpcError::SerError(e) => RpcErrorDetails {
            class: RpcErrorClass::MalformedResponse,
            json_rpc_code: None,
            http_status: None,
            message: e.to_string(),
        },
        alloy::transports::RpcError::DeserError { err, .. } => RpcErrorDetails {
            class: RpcErrorClass::MalformedResponse,
            json_rpc_code: None,
            http_status: None,
            message: err.to_string(),
        },
        alloy::transports::RpcError::Transport(kind) => match kind {
            alloy::transports::TransportErrorKind::HttpError(http_err) => {
                if http_err.status == 429 {
                    RpcErrorDetails {
                        class: RpcErrorClass::RateLimited,
                        json_rpc_code: None,
                        http_status: Some(http_err.status),
                        message: http_err.body.clone(),
                    }
                } else if (500..=599).contains(&http_err.status) {
                    RpcErrorDetails {
                        class: RpcErrorClass::ServerFailure,
                        json_rpc_code: None,
                        http_status: Some(http_err.status),
                        message: http_err.body.clone(),
                    }
                } else if let Ok(v) = serde_json::from_str::<serde_json::Value>(&http_err.body) {
                    if let (Some(code), Some(msg)) = (
                        v.get("error")
                            .and_then(|e| e.get("code"))
                            .and_then(|c| c.as_i64()),
                        v.get("error")
                            .and_then(|e| e.get("message"))
                            .and_then(|m| m.as_str()),
                    ) {
                        let mut details = classify_rpc_error_payload(code, msg);
                        details.http_status = Some(http_err.status);
                        details
                    } else {
                        RpcErrorDetails {
                            class: RpcErrorClass::Unknown,
                            json_rpc_code: None,
                            http_status: Some(http_err.status),
                            message: http_err.body.clone(),
                        }
                    }
                } else {
                    RpcErrorDetails {
                        class: RpcErrorClass::Unknown,
                        json_rpc_code: None,
                        http_status: Some(http_err.status),
                        message: http_err.body.clone(),
                    }
                }
            }
            alloy::transports::TransportErrorKind::Custom(custom_err) => {
                if let Some(io_err) = custom_err.downcast_ref::<std::io::Error>() {
                    use std::io::ErrorKind;
                    let class = match io_err.kind() {
                        ErrorKind::TimedOut
                        | ErrorKind::ConnectionReset
                        | ErrorKind::ConnectionAborted
                        | ErrorKind::ConnectionRefused
                        | ErrorKind::BrokenPipe
                        | ErrorKind::UnexpectedEof => RpcErrorClass::NetworkTimeoutOrConnection,
                        _ => RpcErrorClass::Unknown,
                    };
                    RpcErrorDetails {
                        class,
                        json_rpc_code: None,
                        http_status: None,
                        message: io_err.to_string(),
                    }
                } else {
                    RpcErrorDetails {
                        class: RpcErrorClass::Unknown,
                        json_rpc_code: None,
                        http_status: None,
                        message: custom_err.to_string(),
                    }
                }
            }
            _ => RpcErrorDetails {
                class: RpcErrorClass::Unknown,
                json_rpc_code: None,
                http_status: None,
                message: rpc_err.to_string(),
            },
        },
        _ => RpcErrorDetails {
            class: RpcErrorClass::Unknown,
            json_rpc_code: None,
            http_status: None,
            message: rpc_err.to_string(),
        },
    }
}

fn classify_rpc_error_details(err: &anyhow::Error) -> RpcErrorDetails {
    for cause in err.chain() {
        if let Some(contract_err) = cause.downcast_ref::<alloy::contract::Error>() {
            if let alloy::contract::Error::TransportError(rpc_err) = contract_err {
                return classify_transport_rpc_error(rpc_err);
            }
        }
        if let Some(rpc_err) = cause
            .downcast_ref::<alloy::transports::RpcError<alloy::transports::TransportErrorKind>>()
        {
            return classify_transport_rpc_error(rpc_err);
        }
        if let Some(serde_err) = cause.downcast_ref::<serde_json::Error>() {
            return RpcErrorDetails {
                class: RpcErrorClass::MalformedResponse,
                json_rpc_code: None,
                http_status: None,
                message: serde_err.to_string(),
            };
        }
        if let Some(io_err) = cause.downcast_ref::<std::io::Error>() {
            use std::io::ErrorKind;
            let class = match io_err.kind() {
                ErrorKind::TimedOut
                | ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::ConnectionRefused
                | ErrorKind::BrokenPipe
                | ErrorKind::UnexpectedEof => RpcErrorClass::NetworkTimeoutOrConnection,
                _ => RpcErrorClass::Unknown,
            };
            return RpcErrorDetails {
                class,
                json_rpc_code: None,
                http_status: None,
                message: io_err.to_string(),
            };
        }
    }

    // When no typed RPC/transport/IO cause is present in the error chain,
    // keep the error explicitly Unknown rather than inferring EVM revert from text.
    RpcErrorDetails {
        class: RpcErrorClass::Unknown,
        json_rpc_code: None,
        http_status: None,
        message: format!("{err:#}"),
    }
}

#[cfg(test)]
fn classify_rpc_error(err: &anyhow::Error) -> RpcErrorClass {
    classify_rpc_error_details(err).class
}

async fn retry_async<F, Fut, T>(max_retries: usize, op_name: &str, mut f: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let mut attempt = 0_usize;
    loop {
        match f().await {
            Ok(val) => return Ok(val),
            Err(err) => {
                let details = classify_rpc_error_details(&err);
                if attempt >= max_retries || details.class == RpcErrorClass::EvmExecutionRevert {
                    return Err(err).with_context(|| {
                        format!(
                            "{op_name} failed after {} attempts (class={:?}, code={:?}, http={:?})",
                            attempt + 1,
                            details.class,
                            details.json_rpc_code,
                            details.http_status
                        )
                    });
                }
                let backoff_ms = 400_u64.saturating_mul(1_u64 << attempt.min(5));
                warn!(
                    op = op_name,
                    attempt = attempt + 1,
                    backoff_ms,
                    error_class = ?details.class,
                    json_rpc_code = ?details.json_rpc_code,
                    http_status = ?details.http_status,
                    error_message = %details.message,
                    "Retryable or unknown RPC error, retrying"
                );
                tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
                attempt += 1;
            }
        }
    }
}

fn validate_pool_state_for_research(
    id: &PoolId,
    state: &ProtocolPoolState,
    weth: Address,
    usdc: Address,
) -> std::result::Result<(), String> {
    if !((id.token0 == weth && id.token1 == usdc) || (id.token0 == usdc && id.token1 == weth)) {
        return Err(format!(
            "Unexpected token pair {:?}/{:?}",
            id.token0, id.token1
        ));
    }
    match state {
        ProtocolPoolState::UniswapV2 {
            reserve0, reserve1, ..
        }
        | ProtocolPoolState::AerodromeV2 {
            reserve0, reserve1, ..
        } => {
            if *reserve0 == 0 || *reserve1 == 0 {
                return Err("Zero reserve in V2 pool".to_string());
            }
            let (r_weth, r_usdc) = if id.token0 == weth {
                (*reserve0, *reserve1)
            } else {
                (*reserve1, *reserve0)
            };
            if r_weth < MIN_V2_WETH_RESERVE_WEI || r_usdc < MIN_V2_USDC_RESERVE_RAW {
                return Err(format!(
                    "Insufficient V2 liquidity (weth_wei={r_weth}, usdc_raw={r_usdc})"
                ));
            }
            Ok(())
        }
        ProtocolPoolState::UniswapV3 {
            liquidity,
            tick_completeness,
            ..
        }
        | ProtocolPoolState::AerodromeCL {
            liquidity,
            tick_completeness,
            ..
        } => {
            if *liquidity == 0 {
                return Err("Zero active liquidity in CL pool".to_string());
            }
            if !matches!(tick_completeness, TickMapCompleteness::Complete { .. }) {
                return Err(format!("Incomplete CL tick map: {tick_completeness:?}"));
            }
            Ok(())
        }
    }
}

fn build_directional_routes(
    entries: &[DiscoveredPoolEntry],
    weth: Address,
    usdc: Address,
) -> Vec<(ReplayRouteSpec, Vec<u128>)> {
    let weth_loans = vec![
        10_000_000_000_000_000_u128,  // 0.01 WETH
        50_000_000_000_000_000_u128,  // 0.05 WETH
        100_000_000_000_000_000_u128, // 0.10 WETH
        500_000_000_000_000_000_u128, // 0.50 WETH
    ];
    let usdc_loans = vec![
        25_000_000_u128,    // 25 USDC
        100_000_000_u128,   // 100 USDC
        500_000_000_u128,   // 500 USDC
        1_500_000_000_u128, // 1500 USDC
    ];

    let mut out = Vec::new();
    for a in entries {
        for b in entries {
            if a.leg.pool == b.leg.pool {
                continue;
            }
            out.push((
                ReplayRouteSpec {
                    symbol: format!("WETH->USDC ({}->{})", a.label, b.label),
                    lender: "BalancerV2".to_string(),
                    borrow_token: weth,
                    intermediate_token: usdc,
                    leg1: a.leg.clone(),
                    leg2: b.leg.clone(),
                },
                weth_loans.clone(),
            ));
            out.push((
                ReplayRouteSpec {
                    symbol: format!("USDC->WETH ({}->{})", a.label, b.label),
                    lender: "BalancerV2".to_string(),
                    borrow_token: usdc,
                    intermediate_token: weth,
                    leg1: a.leg.clone(),
                    leg2: b.leg.clone(),
                },
                usdc_loans.clone(),
            ));
        }
    }
    out
}

async fn discover_and_validate_pools<P, T>(
    provider: &P,
    baseline_block: u64,
    max_retries: usize,
) -> Result<(
    Vec<DiscoveredPoolEntry>,
    Vec<InitialPoolSnapshot>,
    RouteRegistryReport,
)>
where
    P: Provider<T>,
    T: alloy::transports::Transport + Clone,
{
    let bid = BlockId::number(baseline_block);
    let weth = Address::from_str(WETH_BASE)?;
    let usdc = Address::from_str(USDC_BASE)?;

    let mut excluded = Vec::new();
    let mut validated = Vec::new();
    let mut snapshots = Vec::new();
    let mut seen_pools = HashSet::new();
    let mut attempted = 0_usize;
    let mut failed_lookups = 0_usize;

    struct CandidatePoolSpec {
        label: String,
        protocol_name: &'static str,
        descriptor: String,
        protocol: PoolProtocol,
        pool: Address,
        router_or_quoter: Address,
        factory: Address,
        fee_or_tick_spacing: i32,
        stable: bool,
    }
    let mut candidates: Vec<CandidatePoolSpec> = Vec::new();

    // 1. Uniswap V2
    let v2_factory_addr = Address::from_str(UNI_V2_FACTORY)?;
    let v2_router_addr = Address::from_str(UNI_V2_ROUTER)?;
    let v2_factory = IUniV2FactoryResearch::new(v2_factory_addr, provider);
    attempted += 1;
    match retry_async(max_retries, "UniV2.getPair", || async {
        Ok(v2_factory.getPair(weth, usdc).block(bid).call().await?.pair)
    })
    .await
    {
        Ok(addr) if addr == Address::ZERO => excluded.push(ExcludedPoolRecord {
            protocol: "UniswapV2".to_string(),
            descriptor: "WETH/USDC".to_string(),
            pool: None,
            reason: "Factory returned zero address".to_string(),
        }),
        Ok(addr) => candidates.push(CandidatePoolSpec {
            label: "UniV2".to_string(),
            protocol_name: "UniswapV2",
            descriptor: "WETH/USDC".to_string(),
            protocol: PoolProtocol::UniswapV2,
            pool: addr,
            router_or_quoter: v2_router_addr,
            factory: v2_factory_addr,
            fee_or_tick_spacing: 0,
            stable: false,
        }),
        Err(e) => {
            failed_lookups += 1;
            excluded.push(ExcludedPoolRecord {
                protocol: "UniswapV2".to_string(),
                descriptor: "WETH/USDC".to_string(),
                pool: None,
                reason: format!("Factory lookup failed: {e}"),
            });
        }
    }

    // 2. Aerodrome V2 (volatile and stable)
    let aero_v2_factory_addr = Address::from_str(AERO_V2_FACTORY)?;
    let aero_v2_router_addr = Address::from_str(AERO_V2_ROUTER)?;
    let aero_v2_factory = IAeroV2FactoryResearch::new(aero_v2_factory_addr, provider);
    for stable in [false, true] {
        attempted += 1;
        let desc = format!("stable={stable}");
        match retry_async(max_retries, "AeroV2.getPool", || async {
            Ok(aero_v2_factory
                .getPool(weth, usdc, stable)
                .block(bid)
                .call()
                .await?
                .pool)
        })
        .await
        {
            Ok(addr) if addr == Address::ZERO => excluded.push(ExcludedPoolRecord {
                protocol: "AerodromeV2".to_string(),
                descriptor: desc,
                pool: None,
                reason: "Factory returned zero address".to_string(),
            }),
            Ok(addr) => candidates.push(CandidatePoolSpec {
                label: if stable {
                    "AeroV2(stable)".to_string()
                } else {
                    "AeroV2(volatile)".to_string()
                },
                protocol_name: "AerodromeV2",
                descriptor: desc,
                protocol: PoolProtocol::AerodromeV2,
                pool: addr,
                router_or_quoter: aero_v2_router_addr,
                factory: aero_v2_factory_addr,
                fee_or_tick_spacing: 0,
                stable,
            }),
            Err(e) => {
                failed_lookups += 1;
                excluded.push(ExcludedPoolRecord {
                    protocol: "AerodromeV2".to_string(),
                    descriptor: desc,
                    pool: None,
                    reason: format!("Factory lookup failed: {e}"),
                });
            }
        }
    }

    // 3. Uniswap V3 across fee tiers
    let v3_factory_addr = Address::from_str(UNI_V3_FACTORY)?;
    let v3_quoter_addr = Address::from_str(UNI_V3_QUOTER_V2)?;
    let v3_factory = IUniV3FactoryResearch::new(v3_factory_addr, provider);
    for fee in [100_u32, 500_u32, 3000_u32, 10000_u32] {
        attempted += 1;
        let desc = format!("fee={fee}");
        let fee_u24 = alloy::primitives::Uint::<24, 1>::from(fee);
        match retry_async(max_retries, "UniV3.getPool", || async {
            Ok(v3_factory
                .getPool(weth, usdc, fee_u24)
                .block(bid)
                .call()
                .await?
                .pool)
        })
        .await
        {
            Ok(addr) if addr == Address::ZERO => excluded.push(ExcludedPoolRecord {
                protocol: "UniswapV3".to_string(),
                descriptor: desc,
                pool: None,
                reason: "Factory returned zero address".to_string(),
            }),
            Ok(addr) => candidates.push(CandidatePoolSpec {
                label: format!("UniV3({fee})"),
                protocol_name: "UniswapV3",
                descriptor: desc,
                protocol: PoolProtocol::UniswapV3,
                pool: addr,
                router_or_quoter: v3_quoter_addr,
                factory: v3_factory_addr,
                fee_or_tick_spacing: fee as i32,
                stable: false,
            }),
            Err(e) => {
                failed_lookups += 1;
                excluded.push(ExcludedPoolRecord {
                    protocol: "UniswapV3".to_string(),
                    descriptor: desc,
                    pool: None,
                    reason: format!("Factory lookup failed: {e}"),
                });
            }
        }
    }

    // 4. Aerodrome Slipstream CL across tick spacings
    let aero_cl_factory_addr = Address::from_str(AERO_CL_FACTORY)?;
    let aero_cl_quoter_addr = Address::from_str(AERO_CL_QUOTER)?;
    let aero_cl_factory = IAeroClFactoryResearch::new(aero_cl_factory_addr, provider);
    for ts in [1_i32, 50_i32, 100_i32, 200_i32, 2000_i32] {
        attempted += 1;
        let desc = format!("tickSpacing={ts}");
        let ts_i24: alloy::primitives::Signed<24, 1> = ts.try_into().expect("valid i24");
        match retry_async(max_retries, "AeroCL.getPool", || async {
            Ok(aero_cl_factory
                .getPool(weth, usdc, ts_i24)
                .block(bid)
                .call()
                .await?
                .pool)
        })
        .await
        {
            Ok(addr) if addr == Address::ZERO => excluded.push(ExcludedPoolRecord {
                protocol: "AerodromeCL".to_string(),
                descriptor: desc,
                pool: None,
                reason: "Factory returned zero address".to_string(),
            }),
            Ok(addr) => candidates.push(CandidatePoolSpec {
                label: format!("AeroCL({ts})"),
                protocol_name: "AerodromeCL",
                descriptor: desc,
                protocol: PoolProtocol::AerodromeCL,
                pool: addr,
                router_or_quoter: aero_cl_quoter_addr,
                factory: aero_cl_factory_addr,
                fee_or_tick_spacing: ts,
                stable: false,
            }),
            Err(e) => {
                failed_lookups += 1;
                excluded.push(ExcludedPoolRecord {
                    protocol: "AerodromeCL".to_string(),
                    descriptor: desc,
                    pool: None,
                    reason: format!("Factory lookup failed: {e}"),
                });
            }
        }
    }

    let mut discovered_nonzero_pools = 0_usize;
    let mut identity_validation_passed = 0_usize;
    let mut identity_validation_failed = 0_usize;
    let mut baseline_state_fetch_passed = 0_usize;
    let mut baseline_state_fetch_failed = 0_usize;
    let mut liquidity_and_tick_validation_passed = 0_usize;
    let mut liquidity_and_tick_validation_excluded = 0_usize;

    // Validate each discovered pool's on-chain metadata and baseline state
    for cand in candidates {
        if !seen_pools.insert(cand.pool) {
            continue;
        }
        discovered_nonzero_pools += 1;
        let pool_id_res: Result<PoolId> = retry_async(max_retries, "PoolMetadata", || async {
            match cand.protocol {
                PoolProtocol::UniswapV2 => {
                    let c = IUniswapV2PairState::new(cand.pool, provider);
                    PoolId::new(
                        BASE_CHAIN_ID,
                        cand.pool,
                        PoolProtocol::UniswapV2,
                        c.token0().block(bid).call().await?._0,
                        c.token1().block(bid).call().await?._0,
                        Some(30),
                        None,
                        None,
                        None,
                    )
                }
                PoolProtocol::AerodromeV2 => {
                    let c = IAerodromeV2PoolState::new(cand.pool, provider);
                    let t0 = c.token0().block(bid).call().await?._0;
                    let t1 = c.token1().block(bid).call().await?._0;
                    let stable = c.stable().block(bid).call().await?._0;
                    PoolId::new(
                        BASE_CHAIN_ID,
                        cand.pool,
                        PoolProtocol::AerodromeV2,
                        t0,
                        t1,
                        None,
                        None,
                        Some(stable),
                        None,
                    )
                }
                PoolProtocol::UniswapV3 => {
                    let c = IUniswapV3PoolState::new(cand.pool, provider);
                    PoolId::new(
                        BASE_CHAIN_ID,
                        cand.pool,
                        PoolProtocol::UniswapV3,
                        c.token0().block(bid).call().await?._0,
                        c.token1().block(bid).call().await?._0,
                        None,
                        Some(c.fee().block(bid).call().await?._0.to::<u32>()),
                        None,
                        Some(c.tickSpacing().block(bid).call().await?._0.as_i32()),
                    )
                }
                PoolProtocol::AerodromeCL => {
                    let c = IAerodromeCLPoolState::new(cand.pool, provider);
                    PoolId::new(
                        BASE_CHAIN_ID,
                        cand.pool,
                        PoolProtocol::AerodromeCL,
                        c.token0().block(bid).call().await?._0,
                        c.token1().block(bid).call().await?._0,
                        None,
                        None,
                        None,
                        Some(c.tickSpacing().block(bid).call().await?._0.as_i32()),
                    )
                }
            }
        })
        .await;

        let pool_id = match pool_id_res {
            Ok(id) => {
                identity_validation_passed += 1;
                id
            }
            Err(e) => {
                identity_validation_failed += 1;
                excluded.push(ExcludedPoolRecord {
                    protocol: cand.protocol_name.to_string(),
                    descriptor: cand.descriptor,
                    pool: Some(cand.pool),
                    reason: format!("Pool metadata fetch failed: {e}"),
                });
                continue;
            }
        };

        let state = match retry_async(max_retries, "fetch_pool_state_at_block", || {
            fetch_pool_state_at_block(provider, &pool_id, bid)
        })
        .await
        {
            Ok(s) => {
                baseline_state_fetch_passed += 1;
                s
            }
            Err(e) => {
                baseline_state_fetch_failed += 1;
                excluded.push(ExcludedPoolRecord {
                    protocol: cand.protocol_name.to_string(),
                    descriptor: cand.descriptor,
                    pool: Some(cand.pool),
                    reason: format!("Baseline pool state fetch failed: {e}"),
                });
                continue;
            }
        };

        if let Err(reason) = validate_pool_state_for_research(&pool_id, &state, weth, usdc) {
            liquidity_and_tick_validation_excluded += 1;
            excluded.push(ExcludedPoolRecord {
                protocol: cand.protocol_name.to_string(),
                descriptor: cand.descriptor,
                pool: Some(cand.pool),
                reason,
            });
            continue;
        }
        liquidity_and_tick_validation_passed += 1;

        validated.push(DiscoveredPoolEntry {
            label: cand.label,
            pool_id: pool_id.clone(),
            leg: VerifiedSwapLeg {
                pool: cand.pool,
                protocol: cand.protocol,
                router_or_quoter: cand.router_or_quoter,
                factory: cand.factory,
                fee_or_tick_spacing: cand.fee_or_tick_spacing,
                stable: cand.stable,
            },
        });
        snapshots.push(InitialPoolSnapshot { id: pool_id, state });
    }

    let route_preview = build_directional_routes(&validated, weth, usdc);
    let weth_borrowed_routes = route_preview
        .iter()
        .filter(|(r, _)| r.borrow_token == weth)
        .count();
    let usdc_borrowed_routes = route_preview
        .iter()
        .filter(|(r, _)| r.borrow_token == usdc)
        .count();

    let factory_lookup_complete = failed_lookups == 0;
    let identity_validation_complete = identity_validation_failed == 0;
    let baseline_state_fetch_complete = baseline_state_fetch_failed == 0;
    let registry_fully_complete =
        factory_lookup_complete && identity_validation_complete && baseline_state_fetch_complete;

    let registry_report = RouteRegistryReport {
        chain_id: BASE_CHAIN_ID,
        baseline_block,
        attempted_factory_lookups: attempted,
        failed_factory_lookups: failed_lookups,
        factory_lookup_complete,
        discovered_nonzero_pools,
        identity_validation_passed,
        identity_validation_failed,
        identity_validation_complete,
        baseline_state_fetch_passed,
        baseline_state_fetch_failed,
        baseline_state_fetch_complete,
        liquidity_and_tick_validation_passed,
        liquidity_and_tick_validation_excluded,
        registry_fully_complete,
        validated_pools: validated.clone(),
        excluded_pools: excluded,
        total_routes: route_preview.len(),
        weth_borrowed_routes,
        usdc_borrowed_routes,
    };

    Ok((validated, snapshots, registry_report))
}

async fn resolve_balancer_financing<P, T>(
    provider: &P,
    block_number: u64,
    block_hash: B256,
    max_retries: usize,
) -> BlockFinancingEvidence
where
    P: Provider<T>,
    T: alloy::transports::Transport + Clone,
{
    let bid = BlockId::number(block_number);
    let vault_addr = Address::from_str(BALANCER_V2_VAULT).expect("valid vault");
    let vault = IBalancerVaultResearch::new(vault_addr, provider);
    let collector_addr =
        match retry_async(max_retries, "Balancer.getProtocolFeesCollector", || async {
            Ok(vault.getProtocolFeesCollector().block(bid).call().await?._0)
        })
        .await
        {
            Ok(addr) => addr,
            Err(e) => {
                return BlockFinancingEvidence {
                    lender: "BalancerV2".to_string(),
                    block_number,
                    block_hash,
                    source_contract: vault_addr,
                    fee_evidence: FinancingFeeEvidence::Unknown {
                        reason: format!("getProtocolFeesCollector failed: {e}"),
                    },
                };
            }
        };
    let collector = IProtocolFeesCollectorResearch::new(collector_addr, provider);
    match retry_async(
        max_retries,
        "Balancer.getFlashLoanFeePercentage",
        || async {
            Ok(collector
                .getFlashLoanFeePercentage()
                .block(bid)
                .call()
                .await?
                ._0)
        },
    )
    .await
    {
        Ok(raw_fee) => {
            let unit = U256::from(100_000_000_000_000_u128);
            let bps_u256 = (raw_fee + unit - U256::from(1)) / unit;
            let fee_bps = u128::try_from(bps_u256).unwrap_or(u128::MAX);
            BlockFinancingEvidence {
                lender: "BalancerV2".to_string(),
                block_number,
                block_hash,
                source_contract: collector_addr,
                fee_evidence: FinancingFeeEvidence::VerifiedOnChain {
                    fee_bps,
                    source: "BalancerV2 ProtocolFeesCollector.getFlashLoanFeePercentage()"
                        .to_string(),
                },
            }
        }
        Err(e) => BlockFinancingEvidence {
            lender: "BalancerV2".to_string(),
            block_number,
            block_hash,
            source_contract: collector_addr,
            fee_evidence: FinancingFeeEvidence::Unknown {
                reason: format!("getFlashLoanFeePercentage failed: {e}"),
            },
        },
    }
}

fn checkpoint_baseline_path(dir: &Path) -> PathBuf {
    dir.join("baseline.json")
}

fn checkpoint_block_path(dir: &Path, block_number: u64) -> PathBuf {
    dir.join("blocks")
        .join(format!("block_{block_number}.json"))
}

fn save_checkpoint_baseline(dir: &Path, baseline: &CheckpointBaseline) -> Result<()> {
    std::fs::create_dir_all(dir.join("blocks"))?;
    std::fs::write(
        checkpoint_baseline_path(dir),
        serde_json::to_string_pretty(baseline)?,
    )?;
    Ok(())
}

fn load_checkpoint_baseline(dir: &Path) -> Result<CheckpointBaseline> {
    let raw = std::fs::read_to_string(checkpoint_baseline_path(dir))
        .with_context(|| format!("Missing checkpoint baseline in {}", dir.display()))?;
    Ok(serde_json::from_str(&raw)?)
}

fn save_checkpoint_block(dir: &Path, blk: &RecordedBlockData) -> Result<()> {
    std::fs::create_dir_all(dir.join("blocks"))?;
    std::fs::write(
        checkpoint_block_path(dir, blk.block_number),
        serde_json::to_string(blk)?,
    )?;
    Ok(())
}

fn load_checkpoint_blocks(
    dir: &Path,
    from_block: u64,
    to_block: u64,
) -> Result<BTreeMap<u64, RecordedBlockData>> {
    let mut map = BTreeMap::new();
    for b in (from_block + 1)..=to_block {
        let p = checkpoint_block_path(dir, b);
        if p.exists() {
            let raw = std::fs::read_to_string(&p)?;
            let blk: RecordedBlockData = serde_json::from_str(&raw)?;
            map.insert(b, blk);
        }
    }
    Ok(map)
}

fn validate_checkpoint_resume(
    loaded: &mut CheckpointBaseline,
    expected_chain_id: u64,
    expected_from_block: u64,
    expected_baseline_hash: B256,
    requested_to_block: u64,
    allow_extend_range: bool,
    expected_config: &CollectionConfigSnapshot,
) -> Result<()> {
    if loaded.chain_id != expected_chain_id {
        bail!(
            "Checkpoint chain_id mismatch: expected {expected_chain_id}, found {}",
            loaded.chain_id
        );
    }
    if loaded.baseline_block != expected_from_block {
        bail!(
            "Checkpoint baseline_block mismatch: expected {expected_from_block}, found {}",
            loaded.baseline_block
        );
    }
    if loaded.baseline_block_hash != expected_baseline_hash {
        bail!(
            "Checkpoint baseline_block_hash mismatch: expected {expected_baseline_hash:?}, found {:?}",
            loaded.baseline_block_hash
        );
    }
    if &loaded.collection_config != expected_config
        || loaded.collection_config.config_fingerprint != expected_config.config_fingerprint
    {
        bail!(
            "Checkpoint collection_config/fingerprint mismatch: expected {:?}, found {:?}",
            expected_config.config_fingerprint,
            loaded.collection_config.config_fingerprint
        );
    }
    if loaded.requested_to_block != requested_to_block {
        if allow_extend_range && requested_to_block > loaded.requested_to_block {
            loaded.requested_to_block = requested_to_block;
        } else {
            bail!(
                "Checkpoint requested_to_block mismatch: checkpoint has {}, requested {} (pass --allow-extend-range to extend)",
                loaded.requested_to_block,
                requested_to_block
            );
        }
    }
    Ok(())
}

fn validate_cached_block_continuity(
    blk: &RecordedBlockData,
    expected_block_number: u64,
    expected_parent_hash: Option<B256>,
) -> Result<()> {
    if blk.block_number != expected_block_number {
        bail!(
            "Cached block number mismatch: expected {expected_block_number}, found {}",
            blk.block_number
        );
    }
    if let Some(exp_parent) = expected_parent_hash {
        if blk.parent_hash != exp_parent {
            bail!(
                "Cached block {} parent_hash mismatch: expected {exp_parent:?}, found {:?}",
                blk.block_number,
                blk.parent_hash
            );
        }
    }
    Ok(())
}

fn token_dir_label(borrow: Address, intermediate: Address) -> String {
    let label = |a: Address| {
        let s = format!("{a:#x}");
        if s.eq_ignore_ascii_case(WETH_BASE) {
            "WETH".to_string()
        } else if s.eq_ignore_ascii_case(USDC_BASE) {
            "USDC".to_string()
        } else {
            s
        }
    };
    format!("{}->{}", label(borrow), label(intermediate))
}

fn protocol_label(p: PoolProtocol) -> &'static str {
    match p {
        PoolProtocol::UniswapV2 => "UniswapV2",
        PoolProtocol::AerodromeV2 => "AerodromeV2",
        PoolProtocol::UniswapV3 => "UniswapV3",
        PoolProtocol::AerodromeCL => "AerodromeCL",
    }
}

fn compute_quote_coverage_report(
    dataset: &HistoricalReplayDataset,
    route_loans: &[(ReplayRouteSpec, Vec<u128>)],
    missing_blocks: &BTreeMap<u64, String>,
) -> Result<QuoteCoverageReport> {
    let mut store = PoolStateStore::new(dataset.chain_id);
    for init in &dataset.initial_pools {
        store.initialize_pool(
            init.id.clone(),
            init.state.clone(),
            dataset.baseline_block,
            dataset.baseline_block_hash,
        )?;
    }

    #[derive(Clone, Copy)]
    enum QuoteLegOutcome {
        RpcQuoterOk,
        LocalStateOk,
        Failed,
        Missing,
        SkippedDependency,
    }

    let mut report = QuoteCoverageReport::default();

    let mut record_leg = |proto: PoolProtocol,
                          dir: &str,
                          route_sym: &str,
                          loan_key: &str,
                          outcome: QuoteLegOutcome| {
        let p_key = protocol_label(proto).to_string();
        let bump = |b: &mut QuoteCoverageBucket| {
            b.expected_quote_evaluations += 1;
            match outcome {
                QuoteLegOutcome::RpcQuoterOk => {
                    b.attempted_quote_evaluations += 1;
                    b.successful_exact_block_rpc_quotes += 1;
                }
                QuoteLegOutcome::LocalStateOk => {
                    b.attempted_quote_evaluations += 1;
                    b.successful_local_state_quotes += 1;
                }
                QuoteLegOutcome::Failed => {
                    b.attempted_quote_evaluations += 1;
                    b.failed_quotes += 1;
                }
                QuoteLegOutcome::Missing => {
                    b.missing_quotes += 1;
                }
                QuoteLegOutcome::SkippedDependency => {
                    b.skipped_dependency_quotes += 1;
                }
            }
        };
        report.expected_quote_evaluations += 1;
        match outcome {
            QuoteLegOutcome::RpcQuoterOk => {
                report.attempted_quote_evaluations += 1;
                report.successful_exact_block_rpc_quotes += 1;
            }
            QuoteLegOutcome::LocalStateOk => {
                report.attempted_quote_evaluations += 1;
                report.successful_local_state_quotes += 1;
            }
            QuoteLegOutcome::Failed => {
                report.attempted_quote_evaluations += 1;
                report.failed_quotes += 1;
            }
            QuoteLegOutcome::Missing => {
                report.missing_quotes += 1;
            }
            QuoteLegOutcome::SkippedDependency => {
                report.skipped_dependency_quotes += 1;
            }
        }
        bump(report.by_protocol.entry(p_key).or_default());
        bump(
            report
                .by_borrow_direction
                .entry(dir.to_string())
                .or_default(),
        );
        bump(report.by_route.entry(route_sym.to_string()).or_default());
        bump(report.by_loan_size.entry(loan_key.to_string()).or_default());
    };

    for blk in &dataset.blocks {
        store.apply_block_logs(
            blk.block_number,
            blk.block_hash,
            blk.parent_hash,
            blk.events.clone(),
        )?;
        let quote_map: HashMap<(Address, Address, Address, u128), u128> = blk
            .recorded_quotes
            .iter()
            .filter(|q| {
                q.chain_id == dataset.chain_id
                    && q.block_number == blk.block_number
                    && q.block_hash == blk.block_hash
                    && q.source == QuoteProvenanceSource::ExactBlockRpcQuoter
            })
            .map(|q| {
                (
                    (q.pool, q.token_in, q.token_out, q.amount_in_wei),
                    q.amount_out_wei,
                )
            })
            .collect();

        for (route, loans) in route_loans {
            let dir = token_dir_label(route.borrow_token, route.intermediate_token);
            let borrow_prefix = dir.split("->").next().unwrap_or("UNKNOWN");
            for &loan_wei in loans {
                let loan_key = format!("{borrow_prefix}:{loan_wei}");
                let (l1_res, l1_outcome) = if route.leg1.protocol == PoolProtocol::UniswapV2 {
                    let v = store
                        .usable_pool_state(&route.leg1.pool, blk.block_number)
                        .ok()
                        .and_then(|rec| {
                            quote_v2_constant_product_out(
                                &rec.id,
                                rec.state.as_ref()?,
                                route.borrow_token,
                                route.intermediate_token,
                                loan_wei,
                            )
                            .ok()
                        })
                        .filter(|&v| v > 0);
                    (
                        v,
                        if v.is_some() {
                            QuoteLegOutcome::LocalStateOk
                        } else {
                            QuoteLegOutcome::Failed
                        },
                    )
                } else {
                    let v = quote_map
                        .get(&(
                            route.leg1.pool,
                            route.borrow_token,
                            route.intermediate_token,
                            loan_wei,
                        ))
                        .copied()
                        .filter(|&v| v > 0);
                    (
                        v,
                        if v.is_some() {
                            QuoteLegOutcome::RpcQuoterOk
                        } else {
                            QuoteLegOutcome::Failed
                        },
                    )
                };

                record_leg(
                    route.leg1.protocol,
                    &dir,
                    &route.symbol,
                    &loan_key,
                    l1_outcome,
                );

                if let Some(l1_out) = l1_res {
                    let l2_outcome = if route.leg2.protocol == PoolProtocol::UniswapV2 {
                        let ok = store
                            .usable_pool_state(&route.leg2.pool, blk.block_number)
                            .ok()
                            .and_then(|rec| {
                                quote_v2_constant_product_out(
                                    &rec.id,
                                    rec.state.as_ref()?,
                                    route.intermediate_token,
                                    route.borrow_token,
                                    l1_out,
                                )
                                .ok()
                            })
                            .is_some_and(|v| v > 0);
                        if ok {
                            QuoteLegOutcome::LocalStateOk
                        } else {
                            QuoteLegOutcome::Failed
                        }
                    } else {
                        let ok = quote_map
                            .get(&(
                                route.leg2.pool,
                                route.intermediate_token,
                                route.borrow_token,
                                l1_out,
                            ))
                            .copied()
                            .is_some_and(|v| v > 0);
                        if ok {
                            QuoteLegOutcome::RpcQuoterOk
                        } else {
                            QuoteLegOutcome::Failed
                        }
                    };
                    record_leg(
                        route.leg2.protocol,
                        &dir,
                        &route.symbol,
                        &loan_key,
                        l2_outcome,
                    );
                } else {
                    record_leg(
                        route.leg2.protocol,
                        &dir,
                        &route.symbol,
                        &loan_key,
                        QuoteLegOutcome::SkippedDependency,
                    );
                }
            }
        }
    }

    // Missing blocks contribute missing quote evaluations for both legs.
    for _missing_b in missing_blocks.keys() {
        for (route, loans) in route_loans {
            let dir = token_dir_label(route.borrow_token, route.intermediate_token);
            let borrow_prefix = dir.split("->").next().unwrap_or("UNKNOWN");
            for &loan_wei in loans {
                let loan_key = format!("{borrow_prefix}:{loan_wei}");
                record_leg(
                    route.leg1.protocol,
                    &dir,
                    &route.symbol,
                    &loan_key,
                    QuoteLegOutcome::Missing,
                );
                record_leg(
                    route.leg2.protocol,
                    &dir,
                    &route.symbol,
                    &loan_key,
                    QuoteLegOutcome::Missing,
                );
            }
        }
    }

    let total_successful = report
        .successful_exact_block_rpc_quotes
        .saturating_add(report.successful_local_state_quotes);
    report.quote_attempt_success_rate = shared::historical_replay::RateWithDenominator::from_counts(
        total_successful,
        report.attempted_quote_evaluations,
        report.failed_quotes,
    );
    let non_successful_total = report
        .failed_quotes
        .saturating_add(report.missing_quotes)
        .saturating_add(report.skipped_dependency_quotes);
    report.total_route_leg_completion_rate =
        shared::historical_replay::RateWithDenominator::from_counts(
            total_successful,
            report.expected_quote_evaluations,
            non_successful_total,
        );
    let non_rpc = report
        .expected_quote_evaluations
        .saturating_sub(report.successful_exact_block_rpc_quotes);
    report.rpc_only_coverage_rate = shared::historical_replay::RateWithDenominator::from_counts(
        report.successful_exact_block_rpc_quotes,
        report.expected_quote_evaluations,
        non_rpc,
    );
    for b in report.by_protocol.values_mut() {
        b.finalize();
    }
    for b in report.by_borrow_direction.values_mut() {
        b.finalize();
    }
    for b in report.by_route.values_mut() {
        b.finalize();
    }
    for b in report.by_loan_size.values_mut() {
        b.finalize();
    }
    Ok(report)
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = dotenvy::dotenv();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = parse_cli_args(std::env::args())?;
    let url = cli.rpc_url.parse().context("Invalid --rpc-url")?;
    let provider = ProviderBuilder::new().on_http(url);
    let chain_id = retry_async(cli.max_retries, "get_chain_id", || async {
        Ok(provider.get_chain_id().await?)
    })
    .await?;
    if chain_id != BASE_CHAIN_ID {
        bail!("Expected Base Mainnet chain_id {BASE_CHAIN_ID}, got {chain_id}");
    }

    let (from_block, to_block) = match (cli.from_block, cli.to_block) {
        (Some(f), Some(t)) => (f, t),
        (Some(f), None) => (f, f.saturating_add(cli.blocks)),
        (None, Some(t)) => (t.saturating_sub(cli.blocks), t),
        (None, None) => {
            let head = retry_async(cli.max_retries, "get_block_number", || async {
                Ok(provider.get_block_number().await?)
            })
            .await?;
            (head.saturating_sub(cli.blocks), head)
        }
    };

    if cli.smoke_benchmark {
        return run_stage_ab_smoke_benchmark(&provider, &cli, from_block, to_block).await;
    }

    let mut resumed_from_checkpoint = false;
    let expected_config = CollectionConfigSnapshot::current();
    let baseline = if cli.resume {
        let dir = cli
            .checkpoint_dir
            .as_ref()
            .context("--resume requires --checkpoint-dir")?;
        let base_blk = retry_async(cli.max_retries, "get_baseline_block", || async {
            provider
                .get_block_by_number(from_block.into(), false.into())
                .await?
                .with_context(|| format!("Baseline block {from_block} not found"))
        })
        .await?;
        if checkpoint_baseline_path(dir).exists() {
            let mut loaded = load_checkpoint_baseline(dir)?;
            let prev_to = loaded.requested_to_block;
            validate_checkpoint_resume(
                &mut loaded,
                BASE_CHAIN_ID,
                from_block,
                base_blk.header.hash,
                to_block,
                cli.allow_extend_range,
                &expected_config,
            )?;
            if loaded.requested_to_block != prev_to {
                save_checkpoint_baseline(dir, &loaded)?;
            }
            resumed_from_checkpoint = true;
            loaded
        } else {
            let (_, snapshots, reg_report) =
                discover_and_validate_pools(&provider, from_block, cli.max_retries).await?;
            let b = CheckpointBaseline {
                chain_id: BASE_CHAIN_ID,
                baseline_block: from_block,
                baseline_block_hash: base_blk.header.hash,
                requested_to_block: to_block,
                collection_config: expected_config,
                initial_pools: snapshots,
                registry_report: reg_report,
            };
            save_checkpoint_baseline(dir, &b)?;
            b
        }
    } else {
        let base_blk = retry_async(cli.max_retries, "get_baseline_block", || async {
            provider
                .get_block_by_number(from_block.into(), false.into())
                .await?
                .with_context(|| format!("Baseline block {from_block} not found"))
        })
        .await?;
        let (_, snapshots, reg_report) =
            discover_and_validate_pools(&provider, from_block, cli.max_retries).await?;
        let b = CheckpointBaseline {
            chain_id: BASE_CHAIN_ID,
            baseline_block: from_block,
            baseline_block_hash: base_blk.header.hash,
            requested_to_block: to_block,
            collection_config: expected_config,
            initial_pools: snapshots,
            registry_report: reg_report,
        };
        if let Some(dir) = &cli.checkpoint_dir {
            save_checkpoint_baseline(dir, &b)?;
        }
        b
    };

    if baseline.registry_report.validated_pools.is_empty() {
        bail!("No validated WETH/USDC pools discovered at baseline block {from_block}");
    }

    let weth = Address::from_str(WETH_BASE)?;
    let usdc = Address::from_str(USDC_BASE)?;
    let route_loans =
        build_directional_routes(&baseline.registry_report.validated_pools, weth, usdc);
    let routes: Vec<ReplayRouteSpec> = route_loans.iter().map(|(r, _)| r.clone()).collect();

    info!(
        rpc = %redact_url_credentials(&cli.rpc_url),
        from_block,
        to_block,
        validated_pools = baseline.registry_report.validated_pools.len(),
        excluded_pools = baseline.registry_report.excluded_pools.len(),
        routes = routes.len(),
        resumed_from_checkpoint,
        "Starting read-only Phase 0.8.0.1 multi-route multi-direction research"
    );

    let mut local_store = PoolStateStore::new(BASE_CHAIN_ID);
    for init in &baseline.initial_pools {
        local_store.initialize_pool(
            init.id.clone(),
            init.state.clone(),
            from_block,
            baseline.baseline_block_hash,
        )?;
    }

    let mut proto_map = HashMap::new();
    let mut addrs = Vec::new();
    for entry in &baseline.registry_report.validated_pools {
        proto_map.insert(entry.pool_id.address, entry.leg.protocol);
        addrs.push(entry.pool_id.address);
    }

    let mut existing_blocks = if let Some(dir) = &cli.checkpoint_dir {
        if resumed_from_checkpoint {
            load_checkpoint_blocks(dir, from_block, to_block)?
        } else {
            BTreeMap::new()
        }
    } else {
        BTreeMap::new()
    };

    let oracle_addr = Address::from_str(BASE_GAS_PRICE_ORACLE_ADDRESS)?;
    let oracle = IGasPriceOracleCost::new(oracle_addr, &provider);
    let sample_calldata = Bytes::from(vec![0xaa_u8; 452]);
    let mut missing_blocks: BTreeMap<u64, String> = BTreeMap::new();
    let mut blocks: Vec<RecordedBlockData> = Vec::new();

    let mut expected_prev_hash: Option<B256> = Some(baseline.baseline_block_hash);
    for b in (from_block + 1)..=to_block {
        if let Some(cached_blk) = existing_blocks.remove(&b) {
            validate_cached_block_continuity(&cached_blk, b, expected_prev_hash)?;
            expected_prev_hash = Some(cached_blk.block_hash);
            local_store.apply_block_logs(
                cached_blk.block_number,
                cached_blk.block_hash,
                cached_blk.parent_hash,
                cached_blk.events.clone(),
            )?;
            blocks.push(cached_blk);
            continue;
        }

        if cli.pace_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(cli.pace_ms)).await;
        }

        let blk = match retry_async(cli.max_retries, "get_block_by_number", || async {
            provider
                .get_block_by_number(b.into(), false.into())
                .await?
                .with_context(|| format!("Block {b} not found"))
        })
        .await
        {
            Ok(blk) => blk,
            Err(e) => {
                expected_prev_hash = None;
                missing_blocks.insert(b, format!("Block header fetch failed: {e}"));
                continue;
            }
        };
        let bid = BlockId::number(b);

        let mut raw_logs = Vec::new();
        let mut logs_err: Option<anyhow::Error> = None;
        for addr_chunk in addrs.chunks(10) {
            let filter = Filter::new()
                .address(addr_chunk.to_vec())
                .from_block(b)
                .to_block(b);
            match retry_async(cli.max_retries, "get_logs", || async {
                Ok(provider.get_logs(&filter).await?)
            })
            .await
            {
                Ok(mut chunk_logs) => raw_logs.append(&mut chunk_logs),
                Err(e) => {
                    logs_err = Some(e);
                    break;
                }
            }
        }
        if let Some(e) = logs_err {
            expected_prev_hash = None;
            missing_blocks.insert(b, format!("get_logs failed: {e}"));
            continue;
        }
        expected_prev_hash = Some(blk.header.hash);
        sort_logs_canonical(&mut raw_logs)?;

        let mut events: Vec<PoolLogEvent> = Vec::new();
        for log in &raw_logs {
            if let Some(&proto) = proto_map.get(&log.address()) {
                if let Some(ev) = decode_pool_log(log, proto)? {
                    events.push(ev);
                }
            }
        }
        local_store.apply_block_logs(b, blk.header.hash, blk.header.parent_hash, events.clone())?;

        let l1_est = retry_async(cli.max_retries, "GasPriceOracle.getL1Fee", || async {
            Ok(u128::try_from(
                oracle
                    .getL1Fee(sample_calldata.clone())
                    .block(bid)
                    .call()
                    .await?
                    ._0,
            )?)
        })
        .await
        .ok();
        let l1_src = l1_est.map(|_| CostSource::EstimatedGasPriceOracleCalldataOnly);
        let financing =
            resolve_balancer_financing(&provider, b, blk.header.hash, cli.max_retries).await;

        let mut recorded_quotes = Vec::new();
        let mut quote_cache: HashMap<(Address, Address, u128), u128> = HashMap::new();
        for (route, loans) in &route_loans {
            for &loan_wei in loans {
                let l1_out = if route.leg1.protocol == PoolProtocol::UniswapV2 {
                    match local_store.usable_pool_state(&route.leg1.pool, b) {
                        Ok(rec) => quote_v2_constant_product_out(
                            &rec.id,
                            rec.state.as_ref().unwrap(),
                            route.borrow_token,
                            route.intermediate_token,
                            loan_wei,
                        )
                        .unwrap_or(0),
                        Err(_) => 0,
                    }
                } else if let Some(&cached) =
                    quote_cache.get(&(route.leg1.pool, route.borrow_token, loan_wei))
                {
                    cached
                } else {
                    match retry_async(cli.max_retries, "quote_leg1", || {
                        quote_leg_at_block(
                            &provider,
                            &route.leg1,
                            route.borrow_token,
                            route.intermediate_token,
                            loan_wei,
                            bid,
                        )
                    })
                    .await
                    {
                        Ok(out) => {
                            quote_cache
                                .insert((route.leg1.pool, route.borrow_token, loan_wei), out);
                            recorded_quotes.push(RecordedPairQuote {
                                chain_id: BASE_CHAIN_ID,
                                block_number: b,
                                block_hash: blk.header.hash,
                                pool: route.leg1.pool,
                                protocol: route.leg1.protocol,
                                token_in: route.borrow_token,
                                token_out: route.intermediate_token,
                                amount_in_wei: loan_wei,
                                amount_out_wei: out,
                                source: QuoteProvenanceSource::ExactBlockRpcQuoter,
                            });
                            out
                        }
                        Err(e) => {
                            warn!(block = b, route = %route.symbol, error = %e, "Leg 1 quote failed");
                            0
                        }
                    }
                };

                if l1_out > 0
                    && route.leg2.protocol != PoolProtocol::UniswapV2
                    && !quote_cache.contains_key(&(
                        route.leg2.pool,
                        route.intermediate_token,
                        l1_out,
                    ))
                {
                    match retry_async(cli.max_retries, "quote_leg2", || {
                        quote_leg_at_block(
                            &provider,
                            &route.leg2,
                            route.intermediate_token,
                            route.borrow_token,
                            l1_out,
                            bid,
                        )
                    })
                    .await
                    {
                        Ok(l2_out) => {
                            quote_cache.insert(
                                (route.leg2.pool, route.intermediate_token, l1_out),
                                l2_out,
                            );
                            recorded_quotes.push(RecordedPairQuote {
                                chain_id: BASE_CHAIN_ID,
                                block_number: b,
                                block_hash: blk.header.hash,
                                pool: route.leg2.pool,
                                protocol: route.leg2.protocol,
                                token_in: route.intermediate_token,
                                token_out: route.borrow_token,
                                amount_in_wei: l1_out,
                                amount_out_wei: l2_out,
                                source: QuoteProvenanceSource::ExactBlockRpcQuoter,
                            });
                        }
                        Err(e) => {
                            warn!(block = b, route = %route.symbol, error = %e, "Leg 2 quote failed");
                        }
                    }
                }
            }
        }

        let rec_blk = RecordedBlockData {
            block_number: b,
            block_hash: blk.header.hash,
            parent_hash: blk.header.parent_hash,
            base_fee_per_gas_wei: blk.header.base_fee_per_gas.map(|x| x as u128),
            estimated_l1_fee_wei: l1_est,
            estimated_l1_fee_source: l1_src,
            financing,
            events,
            recorded_quotes,
        };
        if let Some(dir) = &cli.checkpoint_dir {
            save_checkpoint_block(dir, &rec_blk)?;
            if (b - from_block) % cli.chunk_size == 0 {
                info!(
                    block = b,
                    collected = blocks.len() + 1,
                    expected = (to_block - from_block),
                    "Chunk checkpoint persisted"
                );
            }
        }
        blocks.push(rec_blk);
    }

    let expected_execution_blocks = to_block.saturating_sub(from_block) as usize;
    let block_collection_complete =
        blocks.len() == expected_execution_blocks && missing_blocks.is_empty();

    let dataset = HistoricalReplayDataset {
        chain_id: BASE_CHAIN_ID,
        baseline_block: from_block,
        baseline_block_hash: baseline.baseline_block_hash,
        initial_pools: baseline.initial_pools.clone(),
        blocks,
    };
    let dataset_hash = compute_dataset_hash(&dataset)?;
    let quote_coverage = compute_quote_coverage_report(&dataset, &route_loans, &missing_blocks)?;
    let quote_attempts_complete =
        quote_coverage.failed_quotes == 0 && quote_coverage.missing_quotes == 0;
    let all_route_legs_evaluated =
        quote_attempts_complete && quote_coverage.skipped_dependency_quotes == 0;
    let collection_completeness = CollectionCompletenessReport {
        requested_from_block: from_block,
        requested_to_block: to_block,
        expected_execution_blocks,
        collected_execution_blocks: dataset.blocks.len(),
        missing_blocks,
        resumed_from_checkpoint,
        block_collection_complete,
        registry_fully_complete: baseline.registry_report.registry_fully_complete,
        quote_attempts_complete,
        all_route_legs_evaluated,
        overall_dataset_complete: block_collection_complete
            && baseline.registry_report.registry_fully_complete
            && quote_attempts_complete,
    };

    if let Some(ds_path) = &cli.dataset_out {
        if let Some(parent) = ds_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(ds_path, serde_json::to_string_pretty(&dataset)?)?;
    }

    let policy = VerificationPolicy {
        max_signal_age_blocks: 2,
        min_net_profit_wei: 1,
        allow_estimate_assisted_costs: true,
        min_priority_fee_per_gas_wei: None,
    };
    let cost_assumptions = ReplayCostAssumptions {
        assumed_gas_units: 320_000,
        assumed_priority_fee_wei: 10_000_000,
        l1_calldata_scenario_note:
            "Synthetic 452-byte 0xaa calldata L1 oracle estimate; excludes RLP envelope and actual execution calldata"
                .to_string(),
    };

    let report = replay_historical_dataset_with_route_loans(
        &dataset,
        &route_loans,
        &policy,
        &cost_assumptions,
    )?;
    let summary =
        summarize_replay_report_with_window(&dataset, &routes, &report, cli.window_blocks)?;

    let artifact = ResearchArtifact {
        dataset_hash,
        replay_manifest_hash: summary.replay_manifest_hash,
        collection_completeness,
        quote_coverage,
        route_registry: baseline.registry_report,
        summary,
    };
    let artifact_json = serde_json::to_string_pretty(&artifact)?;
    if let Some(s_path) = &cli.summary_out {
        if let Some(parent) = s_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(s_path, &artifact_json)?;
    }
    println!("{artifact_json}");

    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StageAStateValidationCheck {
    block_number: u64,
    block_hash: B256,
    pool: Address,
    protocol: PoolProtocol,
    matched: bool,
    mismatch_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StageBHistoricalDirectionReport {
    borrow_asset: String,
    routes_count: usize,
    loan_sizes_count: usize,
    blocks_evaluated: usize,
    total_evaluations: usize,
    positive_gross_candidates: usize,
    prefilter_rejected: usize,
    incomplete_tick_or_unavailable_skips: usize,
    wall_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CpuMicrobenchmarkReport {
    description: String,
    routes_count: usize,
    passes: usize,
    total_evaluations: usize,
    wall_ms: u64,
    evals_per_sec: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BatchBenchmarkSummary {
    stats: BatchBenchmarkStats,
    sample_count: usize,
    min_ms: u64,
    median_ms: u64,
    p95_ms: Option<u64>,
    p99_ms: Option<u64>,
    max_ms: u64,
    sustained_wall_ms: u64,
    sustained_rps: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StageBRpcCandidateCheck {
    block_number: u64,
    block_hash: B256,
    borrow_asset: String,
    leg1_pool: Address,
    leg2_pool: Address,
    loan_amount_wei: u128,
    local_leg1_out: u128,
    local_leg2_out: u128,
    rpc_leg1_out: Option<u128>,
    rpc_leg2_out: Option<u128>,
    leg1_exact_match: bool,
    leg2_exact_match: bool,
    rpc_positive_gross: bool,
    status: String,
}

fn extract_log_order_key(log: &alloy::rpc::types::Log) -> Result<(u64, u64, u64)> {
    let bnum = log
        .block_number
        .context("Fail-closed: log missing block_number for canonical ordering")?;
    let tx_idx = log
        .transaction_index
        .context("Fail-closed: log missing transaction_index for canonical ordering")?;
    let log_idx = log
        .log_index
        .context("Fail-closed: log missing log_index for canonical ordering")?;
    Ok((bnum, tx_idx, log_idx))
}

fn sort_logs_canonical(logs: &mut [alloy::rpc::types::Log]) -> Result<()> {
    let mut seen: HashSet<(u64, u64, u64)> = HashSet::with_capacity(logs.len());
    for log in logs.iter() {
        let key = extract_log_order_key(log)?;
        if !seen.insert(key) {
            bail!(
                "Fail-closed: duplicate canonical log ordering key (block={}, tx_index={}, log_index={})",
                key.0,
                key.1,
                key.2
            );
        }
    }
    logs.sort_by_key(|l| {
        (
            l.block_number.expect("checked"),
            l.transaction_index.expect("checked"),
            l.log_index.expect("checked"),
        )
    });
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn evaluate_rpc_candidate_parity(
    block_number: u64,
    block_hash: B256,
    borrow_asset: &str,
    leg1_pool: Address,
    leg2_pool: Address,
    loan_amount_wei: u128,
    local_leg1_out: u128,
    local_leg2_out: u128,
    rpc_leg1_res: Result<u128, String>,
    rpc_leg2_res: Option<Result<u128, String>>,
) -> StageBRpcCandidateCheck {
    match rpc_leg1_res {
        Err(_) => StageBRpcCandidateCheck {
            block_number,
            block_hash,
            borrow_asset: borrow_asset.to_string(),
            leg1_pool,
            leg2_pool,
            loan_amount_wei,
            local_leg1_out,
            local_leg2_out,
            rpc_leg1_out: None,
            rpc_leg2_out: None,
            leg1_exact_match: false,
            leg2_exact_match: false,
            rpc_positive_gross: false,
            status: "LEG1_RPC_FAILED_SKIPPED_DEPENDENCY".to_string(),
        },
        Ok(r1) => match rpc_leg2_res {
            Some(Ok(r2)) => {
                let leg1_exact_match = r1 == local_leg1_out;
                let leg2_exact_match = r2 == local_leg2_out;
                let rpc_positive_gross = r2 > loan_amount_wei;
                let status = if leg1_exact_match && leg2_exact_match {
                    if rpc_positive_gross {
                        "EXACT_MATCH_POSITIVE_GROSS".to_string()
                    } else {
                        "EXACT_MATCH_NOT_POSITIVE_GROSS".to_string()
                    }
                } else {
                    "QUOTE_MISMATCH".to_string()
                };
                StageBRpcCandidateCheck {
                    block_number,
                    block_hash,
                    borrow_asset: borrow_asset.to_string(),
                    leg1_pool,
                    leg2_pool,
                    loan_amount_wei,
                    local_leg1_out,
                    local_leg2_out,
                    rpc_leg1_out: Some(r1),
                    rpc_leg2_out: Some(r2),
                    leg1_exact_match,
                    leg2_exact_match,
                    rpc_positive_gross,
                    status,
                }
            }
            Some(Err(_)) | None => StageBRpcCandidateCheck {
                block_number,
                block_hash,
                borrow_asset: borrow_asset.to_string(),
                leg1_pool,
                leg2_pool,
                loan_amount_wei,
                local_leg1_out,
                local_leg2_out,
                rpc_leg1_out: Some(r1),
                rpc_leg2_out: None,
                leg1_exact_match: r1 == local_leg1_out,
                leg2_exact_match: false,
                rpc_positive_gross: false,
                status: "LEG2_RPC_FAILED".to_string(),
            },
        },
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct DynamicFeeFailureBreakdown {
    batch_level_failures: usize,
    individual_rpc_errors: usize,
    malformed_return_data: usize,
    timeouts: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct ParityBucket {
    checked: usize,
    exact_matches: usize,
    mismatches: usize,
    rpc_failures: usize,
    skipped_dependency: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct StageBParityCoverage {
    by_protocol: BTreeMap<String, ParityBucket>,
    by_pool: BTreeMap<String, ParityBucket>,
    by_borrow_direction: BTreeMap<String, ParityBucket>,
    by_block_tercile: BTreeMap<String, ParityBucket>,
}

fn build_dynamic_fee_target(
    entry: &DiscoveredPoolEntry,
) -> Result<Option<(Address, Address, Bytes)>> {
    use alloy::sol_types::SolCall;
    match entry.pool_id.protocol {
        PoolProtocol::AerodromeCL => {
            let data = Bytes::from(IAeroClPoolFeeResearch::feeCall {}.abi_encode());
            Ok(Some((entry.pool_id.address, entry.pool_id.address, data)))
        }
        PoolProtocol::AerodromeV2 => {
            let stable = entry
                .pool_id
                .stable
                .context("Fail-closed: AerodromeV2 pool missing required stable flag")?;
            let data = Bytes::from(
                IAeroV2FactoryResearch::getFeeCall {
                    pool: entry.pool_id.address,
                    stable,
                }
                .abi_encode(),
            );
            Ok(Some((entry.pool_id.address, entry.leg.factory, data)))
        }
        _ => Ok(None),
    }
}

fn parse_fee_hex_response(hex_str: &str) -> Result<u32> {
    let trimmed = hex_str.trim();
    let Some(clean) = trimmed.strip_prefix("0x") else {
        bail!("Malformed fee hex response missing 0x prefix: '{trimmed}'");
    };
    if clean.is_empty() || !clean.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("Malformed fee hex response: '{trimmed}'");
    }
    let val = U256::from_str_radix(clean, 16)
        .map_err(|e| anyhow::anyhow!("Invalid fee hex value '{trimmed}': {e}"))?;
    u32::try_from(val).map_err(|_| anyhow::anyhow!("Fee value overflows u32: '{trimmed}'"))
}

fn compute_fee_coverage_bps(succeeded: usize, total: usize) -> (u64, bool) {
    if total == 0 {
        return (10_000, true);
    }
    let bps = ((succeeded as u128 * 10_000) / total as u128) as u64;
    let complete = succeeded.saturating_mul(100) >= total.saturating_mul(99);
    (bps, complete)
}

fn block_tercile(bnum: u64, from_block: u64, to_block: u64) -> &'static str {
    let span = to_block.saturating_sub(from_block).max(1);
    let rel = bnum.saturating_sub(from_block);
    if rel * 3 < span {
        "early"
    } else if rel * 3 < span * 2 {
        "middle"
    } else {
        "late"
    }
}

fn select_stratified_candidates<T: Clone>(
    pool: &[(&str, &str, Address, Address, u128, u128, T)],
    max_total: usize,
) -> Vec<T> {
    // Each entry: (tercile, borrow_asset, leg1_pool, leg2_pool, loan, margin_bps, payload)
    let mut selected = Vec::new();
    let mut used = vec![false; pool.len()];
    let mut used_pools: HashSet<(Address, Address)> = HashSet::new();

    // Pass 1: maximize coverage across (tercile, borrow_asset) with distinct pool pairs
    for tercile in ["early", "middle", "late"] {
        for dir in ["WETH", "USDC"] {
            if selected.len() >= max_total {
                return selected;
            }
            if let Some((idx, item)) = pool.iter().enumerate().find(|(i, x)| {
                !used[*i] && x.0 == tercile && x.1 == dir && !used_pools.contains(&(x.2, x.3))
            }) {
                used[idx] = true;
                used_pools.insert((item.2, item.3));
                selected.push(item.6.clone());
            }
        }
    }
    // Pass 2: include near-boundary candidates (margin_bps <= 5) across remaining slots
    for (idx, item) in pool.iter().enumerate() {
        if selected.len() >= max_total {
            break;
        }
        if !used[idx] && item.5 <= 5 {
            used[idx] = true;
            selected.push(item.6.clone());
        }
    }
    // Pass 3: fill remaining slots with any remaining distinct (tercile, dir) items
    for (idx, item) in pool.iter().enumerate() {
        if selected.len() >= max_total {
            break;
        }
        if !used[idx] {
            used[idx] = true;
            selected.push(item.6.clone());
        }
    }
    selected
}

const EXPECTED_STAGE_A_STATE_CHECKS: usize = 16;
const EXPECTED_PREDETERMINED_PARITY_CHECKS: usize = 24;

#[derive(Debug, Clone, Copy)]
struct HistoricalEvaluationGateInput {
    header_continuity_ok: bool,
    state_reconstruction_ok: bool,
    blocks_reconstructed: usize,
    expected_blocks: usize,
    fee_complete: bool,
    state_checks_total: usize,
    expected_state_checks: usize,
    state_mismatches: usize,
    predetermined_parity_checked: usize,
    expected_predetermined_parity_checks: usize,
    parity_mismatches: usize,
    parity_rpc_failures: usize,
    parity_skipped_dependency: usize,
}

fn compute_historical_evaluation_status(input: HistoricalEvaluationGateInput) -> &'static str {
    if !input.header_continuity_ok
        || !input.state_reconstruction_ok
        || input.blocks_reconstructed != input.expected_blocks
    {
        "BLOCKED_INCOMPLETE_RECONSTRUCTION"
    } else if !input.fee_complete {
        "BLOCKED_INCOMPLETE_FEE_COVERAGE"
    } else if input.state_mismatches > 0
        || input.parity_mismatches > 0
        || input.parity_rpc_failures > 0
        || input.parity_skipped_dependency > 0
    {
        "FAILED_PARITY_OR_STATE_MISMATCH"
    } else if input.predetermined_parity_checked == 0 {
        "NOT_VALIDATED_EMPTY_PARITY_SAMPLE"
    } else if input.state_checks_total != input.expected_state_checks
        || input.predetermined_parity_checked != input.expected_predetermined_parity_checks
    {
        "NOT_VALIDATED_INCOMPLETE_VALIDATION_SAMPLE"
    } else {
        "VALIDATED_COMPLETE"
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FeeItemFetchOutcome {
    Ok(String),
    RpcError,
    Timeout,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FeeBatchFetchOutcome {
    Responses(Vec<FeeItemFetchOutcome>),
    BatchError,
    BatchTimeout,
}

async fn run_adaptive_fee_retry_rounds<T, F, Fut>(
    initial_jobs: Vec<T>,
    batch_sizes: &[usize],
    chunk_delay_ms: u64,
    batch_error_backoff_ms: u64,
    round_backoff_ms: &[u64],
    mut exec_batch: F,
) -> (Vec<(T, u32)>, Vec<T>, DynamicFeeFailureBreakdown)
where
    T: Clone,
    F: FnMut(usize, Vec<T>) -> Fut,
    Fut: std::future::Future<Output = FeeBatchFetchOutcome>,
{
    let mut succeeded = Vec::new();
    let mut pending = initial_jobs;
    let mut breakdown = DynamicFeeFailureBreakdown::default();

    for (round_idx, &batch_size) in batch_sizes.iter().enumerate() {
        if pending.is_empty() {
            break;
        }
        let mut next_pending = Vec::new();
        for chunk in pending.chunks(batch_size) {
            match exec_batch(batch_size, chunk.to_vec()).await {
                FeeBatchFetchOutcome::Responses(items) => {
                    let received = items.len();
                    if received > chunk.len() {
                        // Fail closed on overlong response cardinality: reject the whole batch.
                        breakdown.batch_level_failures += 1;
                        next_pending.extend_from_slice(chunk);
                        if batch_error_backoff_ms > 0 {
                            tokio::time::sleep(std::time::Duration::from_millis(
                                batch_error_backoff_ms,
                            ))
                            .await;
                        }
                        continue;
                    }
                    for (job, item) in chunk.iter().zip(items) {
                        match item {
                            FeeItemFetchOutcome::Ok(hex_str) => {
                                match parse_fee_hex_response(&hex_str) {
                                    Ok(fee_val) => succeeded.push((job.clone(), fee_val)),
                                    Err(_) => {
                                        breakdown.malformed_return_data += 1;
                                        next_pending.push(job.clone());
                                    }
                                }
                            }
                            FeeItemFetchOutcome::RpcError => {
                                breakdown.individual_rpc_errors += 1;
                                next_pending.push(job.clone());
                            }
                            FeeItemFetchOutcome::Timeout => {
                                breakdown.timeouts += 1;
                                next_pending.push(job.clone());
                            }
                        }
                    }
                    // Fail closed on incomplete response cardinality: re-queue missing items.
                    if received < chunk.len() {
                        for missing_job in &chunk[received..] {
                            breakdown.individual_rpc_errors += 1;
                            next_pending.push(missing_job.clone());
                        }
                    }
                }
                FeeBatchFetchOutcome::BatchError => {
                    breakdown.batch_level_failures += 1;
                    next_pending.extend_from_slice(chunk);
                    if batch_error_backoff_ms > 0 {
                        tokio::time::sleep(std::time::Duration::from_millis(
                            batch_error_backoff_ms,
                        ))
                        .await;
                    }
                }
                FeeBatchFetchOutcome::BatchTimeout => {
                    breakdown.timeouts += 1;
                    next_pending.extend_from_slice(chunk);
                    if batch_error_backoff_ms > 0 {
                        tokio::time::sleep(std::time::Duration::from_millis(
                            batch_error_backoff_ms,
                        ))
                        .await;
                    }
                }
            }
            if chunk_delay_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(chunk_delay_ms)).await;
            }
        }
        pending = next_pending;
        if !pending.is_empty() {
            let backoff_ms = round_backoff_ms.get(round_idx).copied().unwrap_or(0);
            if backoff_ms > 0 {
                warn!(
                    "Dynamic fee retry round after batch_size={batch_size}: {} lookups remaining; backing off {backoff_ms}ms",
                    pending.len()
                );
                tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
            }
        }
    }

    (succeeded, pending, breakdown)
}

const SCENARIO_GAS_UNITS: u64 = 300_000;
const SCENARIO_PRIORITY_FEES_WEI: &[(u128, &str)] = &[
    (0, "0_gwei_base_fee_only_floor"),
    (1_000_000, "0.001_gwei_low"),
    (10_000_000, "0.01_gwei_moderate"),
];

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ScenarioCostRow {
    priority_fee_label: String,
    priority_fee_wei_per_gas: u128,
    scenario_gas_units: u64,
    l2_execution_fee_eth_wei: u128,
    l1_data_fee_eth_wei: u128,
    l2_execution_fee_borrow_unit: u128,
    l1_data_fee_borrow_unit: u128,
    flash_fee_borrow_unit: u128,
    gross_spread_borrow_unit: i128,
    pre_tax_net_borrow_unit: i128,
    tax_borrow_unit: u128,
    post_tax_net_borrow_unit: i128,
    verdict: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CandidateEconomicsAuditEntry {
    index: usize,
    block_number: u64,
    block_hash: B256,
    borrow_asset: String,
    leg1_pool: Address,
    leg2_pool: Address,
    loan_amount_unit: u128,
    local_leg1_out: u128,
    local_leg2_out: u128,
    obs_rpc_leg1_out: Option<u128>,
    obs_rpc_leg2_out: Option<u128>,
    obs_leg1_exact_match: bool,
    obs_leg2_exact_match: bool,
    obs_rpc_positive_gross: bool,
    obs_gross_spread_borrow_unit: Option<i128>,
    obs_base_fee_per_gas_wei: Option<u128>,
    obs_balancer_fee_pct_e18: Option<String>,
    obs_balancer_fee_source: String,
    obs_l1_fee_eth_wei: Option<u128>,
    obs_l1_fee_source: String,
    obs_ref_usdc_per_eth_e6: Option<u128>,
    obs_ref_rate_source: Option<String>,
    obs_scenarios: Vec<ScenarioCostRow>,
    obs_primary_verdict: String,
    next_block_number: u64,
    next_block_hash: Option<B256>,
    next_parent_hash_ok: bool,
    next_rpc_leg1_out: Option<u128>,
    next_rpc_leg2_out: Option<u128>,
    next_gross_spread_borrow_unit: Option<i128>,
    spread_survived_next_block: bool,
    next_base_fee_per_gas_wei: Option<u128>,
    next_balancer_fee_pct_e18: Option<String>,
    next_l1_fee_eth_wei: Option<u128>,
    next_scenarios: Vec<ScenarioCostRow>,
    next_primary_verdict: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CandidateEconomicsAuditReport {
    chain_id: u64,
    from_block: u64,
    to_block: u64,
    rpc_url_redacted: String,
    cost_disclosure: String,
    scenario_gas_units: u64,
    total_positive_gross_candidates: usize,
    obs_rpc_both_legs_exact_matches: usize,
    obs_rpc_mismatches: usize,
    obs_rpc_failures: usize,
    obs_positive_net_at_0_gwei: usize,
    obs_positive_net_at_0_001_gwei: usize,
    obs_positive_net_at_0_01_gwei: usize,
    obs_negative_net_at_0_001_gwei: usize,
    obs_incomplete_cost_evidence: usize,
    next_spread_survived_count: usize,
    next_spread_closed_count: usize,
    next_positive_net_at_0_001_gwei: usize,
    next_negative_net_at_0_001_gwei: usize,
    next_incomplete_cost_evidence: usize,
    research_limitations: Vec<String>,
    candidates: Vec<CandidateEconomicsAuditEntry>,
}

fn convert_eth_wei_to_borrow_unit(
    eth_wei: u128,
    borrow_asset: &str,
    ref_usdc_per_eth_e6: Option<u128>,
) -> Option<u128> {
    if borrow_asset == "WETH" {
        Some(eth_wei)
    } else {
        let rate = ref_usdc_per_eth_e6?;
        // Ceiling division so gas/L1 costs are never understated in USDC (6 decimals).
        let num = U256::from(eth_wei).checked_mul(U256::from(rate))?;
        let denom = U256::from(1_000_000_000_000_000_000u128);
        let q = num.checked_add(denom - U256::from(1u8))? / denom;
        u128::try_from(q).ok()
    }
}

fn compute_flash_fee_ceil(loan: u128, fee_pct_e18: U256) -> Option<u128> {
    if fee_pct_e18.is_zero() {
        return Some(0);
    }
    let scale = U256::from(1_000_000_000_000_000_000u128);
    let num = U256::from(loan).checked_mul(fee_pct_e18)?;
    let q = num.checked_add(scale - U256::from(1u8))? / scale;
    u128::try_from(q).ok()
}

#[allow(clippy::too_many_arguments)]
fn evaluate_candidate_cost_scenario(
    borrow_asset: &str,
    loan: u128,
    rpc_leg2_out: Option<u128>,
    base_fee_per_gas_wei: Option<u128>,
    balancer_fee_pct_e18: Option<U256>,
    l1_fee_eth_wei: Option<u128>,
    ref_usdc_per_eth_e6: Option<u128>,
    is_next_block: bool,
) -> (Vec<ScenarioCostRow>, String) {
    let Some(leg2_out) = rpc_leg2_out else {
        return (Vec::new(), "INCOMPLETE_COST_EVIDENCE".to_string());
    };
    let gross_signed = (leg2_out as i128) - (loan as i128);
    if is_next_block && gross_signed <= 0 {
        return (Vec::new(), "SPREAD_CLOSED_NEXT_BLOCK".to_string());
    }
    let (Some(base_fee), Some(fee_pct), Some(l1_eth)) =
        (base_fee_per_gas_wei, balancer_fee_pct_e18, l1_fee_eth_wei)
    else {
        return (Vec::new(), "INCOMPLETE_COST_EVIDENCE".to_string());
    };
    let Some(flash_fee) = compute_flash_fee_ceil(loan, fee_pct) else {
        return (Vec::new(), "INCOMPLETE_COST_EVIDENCE".to_string());
    };
    let Some(l1_borrow) = convert_eth_wei_to_borrow_unit(l1_eth, borrow_asset, ref_usdc_per_eth_e6)
    else {
        return (Vec::new(), "INCOMPLETE_COST_EVIDENCE".to_string());
    };

    let mut rows = Vec::with_capacity(SCENARIO_PRIORITY_FEES_WEI.len());
    for &(prio_wei, label) in SCENARIO_PRIORITY_FEES_WEI {
        let Some(eff_gas_price) = base_fee.checked_add(prio_wei) else {
            return (Vec::new(), "INCOMPLETE_COST_EVIDENCE".to_string());
        };
        let Some(l2_eth) = eff_gas_price.checked_mul(SCENARIO_GAS_UNITS as u128) else {
            return (Vec::new(), "INCOMPLETE_COST_EVIDENCE".to_string());
        };
        let Some(l2_borrow) =
            convert_eth_wei_to_borrow_unit(l2_eth, borrow_asset, ref_usdc_per_eth_e6)
        else {
            return (Vec::new(), "INCOMPLETE_COST_EVIDENCE".to_string());
        };
        let total_cost = (flash_fee as i128)
            .saturating_add(l2_borrow as i128)
            .saturating_add(l1_borrow as i128);
        let pre_tax_net = gross_signed.saturating_sub(total_cost);
        let (tax, post_tax_net) = if pre_tax_net > 0 {
            match shared::opportunity_verifier::compute_post_tax_net_wei(pre_tax_net as u128) {
                Ok((t, net)) => (t, net as i128),
                Err(_) => return (Vec::new(), "INCOMPLETE_COST_EVIDENCE".to_string()),
            }
        } else {
            (0, pre_tax_net)
        };
        let verdict = if pre_tax_net > 0 {
            "POSITIVE_NET_SCENARIO".to_string()
        } else {
            "NEGATIVE_NET_AFTER_COSTS".to_string()
        };
        rows.push(ScenarioCostRow {
            priority_fee_label: label.to_string(),
            priority_fee_wei_per_gas: prio_wei,
            scenario_gas_units: SCENARIO_GAS_UNITS,
            l2_execution_fee_eth_wei: l2_eth,
            l1_data_fee_eth_wei: l1_eth,
            l2_execution_fee_borrow_unit: l2_borrow,
            l1_data_fee_borrow_unit: l1_borrow,
            flash_fee_borrow_unit: flash_fee,
            gross_spread_borrow_unit: gross_signed,
            pre_tax_net_borrow_unit: pre_tax_net,
            tax_borrow_unit: tax,
            post_tax_net_borrow_unit: post_tax_net,
            verdict,
        });
    }

    let primary_verdict = rows
        .get(1)
        .map(|r| r.verdict.clone())
        .unwrap_or_else(|| "INCOMPLETE_COST_EVIDENCE".to_string());
    (rows, primary_verdict)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SmokeBenchmarkReport {
    chain_id: u64,
    from_block: u64,
    to_block: u64,
    block_count: u64,
    rpc_url_redacted: String,
    historical_evaluation_status: String,
    validated_pool_count: usize,
    identity_cache_stats: DeploymentCacheStats,
    parity_reports: Vec<LocalQuoteParityReport>,
    parity_skipped_incomplete_ticks: usize,
    parity_exact_matches: usize,
    parity_max_diff_bps_x100: u128,
    batch_benchmarks: Vec<BatchBenchmarkSummary>,
    stage_a_header_batches: usize,
    stage_a_headers_verified: usize,
    stage_a_continuity_ok: bool,
    stage_a_get_logs_calls: usize,
    stage_a_total_logs: usize,
    stage_a_decoded_events: usize,
    stage_a_blocks_reconstructed: usize,
    stage_a_state_reconstruction_ok: bool,
    stage_a_state_validation_checks: Vec<StageAStateValidationCheck>,
    stage_a_state_validation_matches: usize,
    stage_a_state_validation_mismatches: usize,
    stage_a_dynamic_fee_lookups: usize,
    stage_a_dynamic_fee_succeeded: usize,
    stage_a_dynamic_fee_changes_detected: usize,
    stage_a_dynamic_fee_unavailable: usize,
    stage_a_dynamic_fee_coverage_bps: u64,
    stage_a_dynamic_fee_complete: bool,
    stage_a_dynamic_fee_failures: DynamicFeeFailureBreakdown,
    stage_a_wall_ms: u64,
    stage_b_historical_weth_borrow: StageBHistoricalDirectionReport,
    stage_b_historical_usdc_borrow: StageBHistoricalDirectionReport,
    stage_b_predetermined_parity_checks: Vec<LocalQuoteParityReport>,
    stage_b_predetermined_parity_exact_matches: usize,
    stage_b_predetermined_parity_mismatches: usize,
    stage_b_rpc_candidate_checks: Vec<StageBRpcCandidateCheck>,
    stage_b_rpc_exact_matches: usize,
    stage_b_rpc_mismatches: usize,
    stage_b_rpc_positive_gross_confirmed: usize,
    stage_b_rpc_failures: usize,
    stage_b_rpc_skipped_dependency: usize,
    stage_b_parity_coverage: StageBParityCoverage,
    cpu_microbenchmark_repeated_state: CpuMicrobenchmarkReport,
}

async fn resolve_exact_pool_fee<P, T>(
    provider: &P,
    entry: &DiscoveredPoolEntry,
    block_id: BlockId,
    max_retries: usize,
) -> Result<u32>
where
    P: Provider<T> + Clone,
    T: alloy::transports::Transport + Clone,
{
    match entry.pool_id.protocol {
        PoolProtocol::UniswapV2 => Ok(entry.pool_id.fee_bps.unwrap_or(30)),
        PoolProtocol::UniswapV3 => {
            Ok(u32::try_from(entry.leg.fee_or_tick_spacing)
                .context("Invalid UniswapV3 fee tier")?)
        }
        PoolProtocol::AerodromeV2 => {
            let factory = IAeroV2FactoryResearch::new(entry.leg.factory, provider);
            let stable = entry
                .pool_id
                .stable
                .context("Fail-closed: AerodromeV2 pool missing required stable flag")?;
            let fee = retry_async(max_retries, "aero_v2_get_fee", || async {
                Ok(factory
                    .getFee(entry.pool_id.address, stable)
                    .block(block_id)
                    .call()
                    .await?
                    ._0)
            })
            .await?;
            Ok(u32::try_from(fee).context("AerodromeV2 fee overflows u32")?)
        }
        PoolProtocol::AerodromeCL => {
            let pool = IAeroClPoolFeeResearch::new(entry.pool_id.address, provider);
            let fee = retry_async(max_retries, "aero_cl_fee", || async {
                Ok(pool.fee().block(block_id).call().await?._0)
            })
            .await?;
            Ok(u32::from(fee.to::<u32>()))
        }
    }
}

async fn benchmark_header_batch_size<P, T>(
    provider: &P,
    start_block: u64,
    total_requests: usize,
    batch_size: usize,
) -> Result<BatchBenchmarkSummary>
where
    P: Provider<T> + Clone,
    T: alloy::transports::Transport + Clone,
{
    let min_pace = ((batch_size as u64) * 30).max(250);
    let cfg = BatchRpcConfig {
        batch_size,
        max_concurrency: 1,
        min_pacing_ms: min_pace,
        max_pacing_ms: 8_000,
    };
    let scheduler = AdaptiveBatchScheduler::new(&cfg)?;
    let mut stats = BatchBenchmarkStats {
        batch_size,
        total_requests,
        ..Default::default()
    };
    let bench_t0 = std::time::Instant::now();

    let blocks: Vec<u64> = (start_block..start_block + total_requests as u64).collect();
    for chunk in blocks.chunks(batch_size) {
        let _permit = scheduler.acquire().await?;
        let t0 = std::time::Instant::now();
        let mut batch = alloy::rpc::client::BatchRequest::new(provider.client());
        let mut waiters = Vec::with_capacity(chunk.len());
        for &blk in chunk {
            let tag = format!("0x{blk:x}");
            let w = batch
                .add_call::<_, Option<serde_json::Value>>("eth_getBlockByNumber", &(tag, false))?;
            waiters.push(w);
        }
        stats.total_batches += 1;
        match batch.send().await {
            Ok(()) => {
                let elapsed = t0.elapsed().as_millis() as u64;
                stats.latencies_ms.push(elapsed);
                let mut had_err = false;
                for w in waiters {
                    match w.await {
                        Ok(Some(val)) => {
                            stats.succeeded_requests += 1;
                            if let Ok(bytes) = serde_json::to_vec(&val) {
                                stats.response_bytes_total += bytes.len() as u64;
                            }
                        }
                        Ok(None) => {
                            had_err = true;
                            stats.partial_failed_requests += 1;
                        }
                        Err(e) => {
                            had_err = true;
                            stats.partial_failed_requests += 1;
                            let msg = e.to_string().to_lowercase();
                            if msg.contains("429") || msg.contains("rate") {
                                stats.rate_limited_errors += 1;
                            } else if msg.contains("timeout") {
                                stats.timeout_errors += 1;
                            } else {
                                stats.other_errors += 1;
                            }
                        }
                    }
                }
                if had_err {
                    scheduler.record_throttled_or_error();
                } else {
                    scheduler.record_clean_batch();
                }
            }
            Err(e) => {
                let elapsed = t0.elapsed().as_millis() as u64;
                stats.latencies_ms.push(elapsed);
                stats.partial_failed_requests += chunk.len();
                let msg = e.to_string().to_lowercase();
                if msg.contains("429") || msg.contains("rate") {
                    stats.rate_limited_errors += 1;
                } else if msg.contains("timeout") {
                    stats.timeout_errors += 1;
                } else {
                    stats.other_errors += 1;
                }
                scheduler.record_throttled_or_error();
            }
        }
    }

    let sustained_wall_ms = bench_t0.elapsed().as_millis().max(1) as u64;
    let sustained_rps =
        ((stats.succeeded_requests as u128 * 1000) / sustained_wall_ms as u128) as u64;
    let min_ms = stats.latencies_ms.iter().copied().min().unwrap_or(0);
    let max_ms = stats.latencies_ms.iter().copied().max().unwrap_or(0);
    let sample_count = stats.latencies_ms.len();
    let median_ms = stats.percentile_ms(50);
    let p95_ms = stats.checked_percentile_ms(95, 20);
    let p99_ms = stats.checked_percentile_ms(99, 20);
    Ok(BatchBenchmarkSummary {
        stats,
        sample_count,
        min_ms,
        median_ms,
        p95_ms,
        p99_ms,
        max_ms,
        sustained_wall_ms,
        sustained_rps,
    })
}

async fn run_stage_ab_smoke_benchmark<P, T>(
    provider: &P,
    cli: &CliArgs,
    from_block: u64,
    to_block: u64,
) -> Result<()>
where
    P: Provider<T> + Clone,
    T: alloy::transports::Transport + Clone,
{
    let weth = Address::from_str(WETH_BASE)?;
    let usdc = Address::from_str(USDC_BASE)?;

    let base_blk = retry_async(cli.max_retries, "get_baseline_block", || async {
        provider
            .get_block_by_number(from_block.into(), false.into())
            .await?
            .with_context(|| format!("Baseline block {from_block} not found"))
    })
    .await?;
    let base_hash = base_blk.header.hash;
    let base_block_id = BlockId::Hash(base_hash.into());

    info!(
        "Phase 0.8.0.2.2 smoke benchmark: blocks {}..={} ({} blocks)",
        from_block,
        to_block,
        to_block.saturating_sub(from_block) + 1
    );

    let (entries, snapshots, reg_report) =
        discover_and_validate_pools(provider, from_block, cli.max_retries).await?;
    if !reg_report.registry_fully_complete {
        warn!(
            "Registry discovery reported incomplete: factory_complete={} identity_complete={} state_complete={}",
            reg_report.factory_lookup_complete,
            reg_report.identity_validation_complete,
            reg_report.baseline_state_fetch_complete
        );
    }

    // 1. Deployment-Identity Cache verification (pass 1 misses, pass 2 hits)
    let id_cache = DeploymentIdentityCache::new();
    for pass in 0..2 {
        for entry in &entries {
            verify_leg_pool_deployment_cached(
                provider,
                &id_cache,
                BASE_CHAIN_ID,
                &entry.leg,
                weth,
                usdc,
                base_block_id,
            )
            .await?;
        }
        if pass == 0 {
            info!("Deployment cache pass 1: {:?}", id_cache.stats());
        }
    }
    let identity_cache_stats = id_cache.stats();

    // 2. Live exact-block local-vs-RPC parity check across all validated pools
    let mut pool_params: HashMap<Address, LocalPoolParams> = HashMap::new();
    let mut pool_states: HashMap<Address, ProtocolPoolState> = HashMap::new();
    for snap in &snapshots {
        pool_states.insert(snap.id.address, snap.state.clone());
    }

    let mut parity_reports = Vec::new();
    let mut parity_skipped_incomplete_ticks = 0usize;
    let mut parity_exact_matches = 0usize;
    let mut parity_max_diff_bps_x100 = 0u128;

    for entry in &entries {
        let fee_val =
            resolve_exact_pool_fee(provider, entry, base_block_id, cli.max_retries).await?;
        let (dec0, dec1) = if entry.pool_id.token0 == weth {
            (18u8, 6u8)
        } else {
            (6u8, 18u8)
        };
        let params = LocalPoolParams {
            token0: entry.pool_id.token0,
            token1: entry.pool_id.token1,
            decimals0: dec0,
            decimals1: dec1,
            fee_bps_or_pips: fee_val,
        };
        pool_params.insert(entry.pool_id.address, params);

        let state = pool_states
            .get(&entry.pool_id.address)
            .context("Missing baseline state for validated pool")?;
        if let Some(TickMapCompleteness::Incomplete { .. }) = state.tick_completeness() {
            parity_skipped_incomplete_ticks += 1;
            continue;
        }

        for (tin, tout, amt) in [
            (weth, usdc, 50_000_000_000_000_000u128), // 0.05 WETH
            (usdc, weth, 100_000_000u128),            // 100 USDC
        ] {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let report = retry_async(cli.max_retries, "parity_validate", || async {
                validate_local_quote_against_rpc(
                    provider, &entry.leg, state, &params, tin, tout, amt, from_block, base_hash,
                )
                .await
            })
            .await?;
            if report.exact_match {
                parity_exact_matches += 1;
            }
            parity_max_diff_bps_x100 = parity_max_diff_bps_x100.max(report.diff_bps_x100);
            parity_reports.push(report);
        }
    }

    // 3. Stage A: 500-block <=10-address chunked eth_getLogs + contiguous batched headers
    let stage_a_t0 = std::time::Instant::now();
    let pool_addrs: Vec<Address> = entries.iter().map(|e| e.pool_id.address).collect();
    info!(
        "Stage A getLogs starting: {} pools across {}..={} ({} chunks)",
        pool_addrs.len(),
        from_block,
        to_block,
        pool_addrs.chunks(10).len()
    );
    let mut stage_a_get_logs_calls = 0usize;
    let mut stage_a_total_logs = 0usize;
    let mut stage_a_decoded_events = 0usize;
    let mut proto_map: HashMap<Address, PoolProtocol> = HashMap::new();
    for entry in &entries {
        proto_map.insert(entry.pool_id.address, entry.leg.protocol);
    }
    let mut events_by_block: BTreeMap<u64, Vec<(u64, u64, PoolLogEvent)>> = BTreeMap::new();

    let mut cur = from_block + 1;
    while cur <= to_block {
        let end = (cur + cli.chunk_size.min(10) - 1).min(to_block);
        for addr_chunk in pool_addrs.chunks(10) {
            let filter = Filter::new()
                .address(addr_chunk.to_vec())
                .from_block(cur)
                .to_block(end);
            let mut logs_opt = None;
            let mut last_err = None;
            for cooldown in 0..3 {
                match retry_async(cli.max_retries, "stage_a_get_logs", || async {
                    Ok(provider.get_logs(&filter).await?)
                })
                .await
                {
                    Ok(l) => {
                        logs_opt = Some(l);
                        break;
                    }
                    Err(e) => {
                        last_err = Some(e);
                        if cooldown < 2 {
                            warn!(
                                "stage_a_get_logs hit rolling rate limit (cooldown {}); sleeping 65s",
                                cooldown + 1
                            );
                            tokio::time::sleep(std::time::Duration::from_secs(65)).await;
                        }
                    }
                }
            }
            let logs = match logs_opt {
                Some(l) => l,
                None => return Err(last_err.unwrap()),
            };
            stage_a_get_logs_calls += 1;
            stage_a_total_logs += logs.len();
            for log in logs {
                if let Some(&proto) = proto_map.get(&log.address()) {
                    if let Some(ev) = decode_pool_log(&log, proto)? {
                        let (bnum, tx_idx, log_idx) = extract_log_order_key(&log)?;
                        stage_a_decoded_events += 1;
                        events_by_block
                            .entry(bnum)
                            .or_default()
                            .push((tx_idx, log_idx, ev));
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
        cur = end + 1;
    }

    let total_blocks = (to_block - from_block + 1) as usize;
    let mut headers: Vec<(u64, B256, B256)> = Vec::with_capacity(total_blocks);
    let mut stage_a_header_batches = 0usize;
    let blk_list: Vec<u64> = (from_block..=to_block).collect();
    for chunk in blk_list.chunks(20) {
        let chunk_vec = chunk.to_vec();
        let batch_blocks = match retry_async(cli.max_retries, "stage_a_header_batch", || {
            let chunk_inner = chunk_vec.clone();
            async move {
                let mut batch = alloy::rpc::client::BatchRequest::new(provider.client());
                let mut waiters = Vec::with_capacity(chunk_inner.len());
                for &b in &chunk_inner {
                    waiters.push(batch.add_call::<_, Option<alloy::rpc::types::Block>>(
                        "eth_getBlockByNumber",
                        &(format!("0x{b:x}"), false),
                    )?);
                }
                batch.send().await?;
                let mut out = Vec::with_capacity(waiters.len());
                for w in waiters {
                    if let Some(blk) = w.await? {
                        out.push((blk.header.number, blk.header.hash, blk.header.parent_hash));
                    }
                }
                Ok(out)
            }
        })
        .await
        {
            Ok(b) => b,
            Err(_) => {
                warn!("stage_a_header_batch hit rolling rate limit; cooling down 65s before retry");
                tokio::time::sleep(std::time::Duration::from_secs(65)).await;
                retry_async(
                    cli.max_retries,
                    "stage_a_header_batch_after_cooldown",
                    || {
                        let chunk_inner = chunk_vec.clone();
                        async move {
                            let mut batch =
                                alloy::rpc::client::BatchRequest::new(provider.client());
                            let mut waiters = Vec::with_capacity(chunk_inner.len());
                            for &b in &chunk_inner {
                                waiters.push(
                                    batch.add_call::<_, Option<alloy::rpc::types::Block>>(
                                        "eth_getBlockByNumber",
                                        &(format!("0x{b:x}"), false),
                                    )?,
                                );
                            }
                            batch.send().await?;
                            let mut out = Vec::with_capacity(waiters.len());
                            for w in waiters {
                                if let Some(blk) = w.await? {
                                    out.push((
                                        blk.header.number,
                                        blk.header.hash,
                                        blk.header.parent_hash,
                                    ));
                                }
                            }
                            Ok(out)
                        }
                    },
                )
                .await?
            }
        };
        stage_a_header_batches += 1;
        headers.extend(batch_blocks);
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }

    let mut stage_a_continuity_ok = headers.len() == total_blocks;
    for win in headers.windows(2) {
        if win[1].0 != win[0].0 + 1 || win[1].2 != win[0].1 {
            stage_a_continuity_ok = false;
            break;
        }
    }
    if !stage_a_continuity_ok {
        bail!("Stage A header continuity failed across {from_block}..={to_block}");
    }

    // Reconstruct all 500 historical block states via PoolStateStore and evaluate distinct-block Stage B
    let mut local_store = PoolStateStore::new(BASE_CHAIN_ID);
    for snap in &snapshots {
        local_store.initialize_pool(snap.id.clone(), snap.state.clone(), from_block, base_hash)?;
    }

    let mut routes = Vec::new();
    for a in &entries {
        for b in &entries {
            if a.pool_id.address != b.pool_id.address {
                routes.push((a, b));
            }
        }
    }
    let weth_loans = [
        10_000_000_000_000_000u128,
        50_000_000_000_000_000u128,
        250_000_000_000_000_000u128,
        1_000_000_000_000_000_000u128,
    ];
    let usdc_loans = [25_000_000u128, 100_000_000, 500_000_000, 2_500_000_000];

    let mut weth_hist = StageBHistoricalDirectionReport {
        borrow_asset: "WETH".to_string(),
        routes_count: routes.len(),
        loan_sizes_count: weth_loans.len(),
        blocks_evaluated: 0,
        total_evaluations: 0,
        positive_gross_candidates: 0,
        prefilter_rejected: 0,
        incomplete_tick_or_unavailable_skips: 0,
        wall_ms: 0,
    };
    let mut usdc_hist = StageBHistoricalDirectionReport {
        borrow_asset: "USDC".to_string(),
        routes_count: routes.len(),
        loan_sizes_count: usdc_loans.len(),
        blocks_evaluated: 0,
        total_evaluations: 0,
        positive_gross_candidates: 0,
        prefilter_rejected: 0,
        incomplete_tick_or_unavailable_skips: 0,
        wall_ms: 0,
    };

    let mut validation_targets: Vec<(&DiscoveredPoolEntry, u64, B256)> = Vec::new();
    let mut seen_proto = HashSet::new();
    let mut rep_entries: Vec<&DiscoveredPoolEntry> = Vec::new();
    for entry in &entries {
        if seen_proto.insert(entry.pool_id.protocol) {
            rep_entries.push(entry);
        }
    }
    let mut stage_a_blocks_reconstructed = 0usize;
    let mut stage_a_state_reconstruction_ok = true;
    #[allow(clippy::type_complexity)]
    let mut weth_hist_candidates: Vec<(
        u64,
        B256,
        &DiscoveredPoolEntry,
        &DiscoveredPoolEntry,
        Address,
        Address,
        u128,
        u128,
        u128,
    )> = Vec::new();
    #[allow(clippy::type_complexity)]
    let mut usdc_hist_candidates: Vec<(
        u64,
        B256,
        &DiscoveredPoolEntry,
        &DiscoveredPoolEntry,
        Address,
        Address,
        u128,
        u128,
        u128,
    )> = Vec::new();
    #[allow(clippy::type_complexity)]
    let mut all_positive_gross_candidates: Vec<(
        &'static str,
        u64,
        B256,
        &DiscoveredPoolEntry,
        &DiscoveredPoolEntry,
        Address,
        Address,
        u128,
        u128,
        u128,
    )> = Vec::new();
    let mut reconstructed_checkpoints: HashMap<(u64, Address), ProtocolPoolState> = HashMap::new();

    // Batch-fetch historical per-block dynamic fees for all AerodromeCL and AerodromeV2 pools
    // using bounded exponential backoff and adaptive chunk-size splitting (50 -> 25 -> 10 -> 1).
    let mut dynamic_fee_targets: Vec<(Address, Address, Bytes)> = Vec::new();
    for entry in &entries {
        if let Some(target) = build_dynamic_fee_target(entry)? {
            dynamic_fee_targets.push(target);
        }
    }

    let mut historical_fees: HashMap<(u64, Address), u32> = HashMap::new();
    let mut stage_a_dynamic_fee_changes_detected = 0usize;
    let mut pending_jobs: Vec<(u64, B256, Address, Address, Bytes)> = Vec::new();
    for &(bnum, bhash, _) in headers.iter().skip(1) {
        for (pool_addr, target_addr, calldata) in &dynamic_fee_targets {
            pending_jobs.push((bnum, bhash, *pool_addr, *target_addr, calldata.clone()));
        }
    }
    let stage_a_dynamic_fee_lookups = pending_jobs.len();

    let (fee_succeeded_rows, fee_pending_rows, stage_a_dynamic_fee_failures) =
        run_adaptive_fee_retry_rounds(
            pending_jobs,
            &[50usize, 25, 10, 1],
            300,
            800,
            &[1_000, 2_000, 4_000, 0],
            |_batch_size, chunk| async move {
                let mut batch = alloy::rpc::client::BatchRequest::new(provider.client());
                let mut waiters = Vec::with_capacity(chunk.len());
                for (_bnum, bhash, _pool_addr, target_addr, calldata) in &chunk {
                    let call_obj = serde_json::json!({
                        "to": format!("{target_addr:?}"),
                        "data": format!("0x{}", alloy::hex::encode(calldata)),
                    });
                    let block_tag = serde_json::json!({ "blockHash": format!("{bhash:?}") });
                    match batch.add_call::<_, String>("eth_call", &(call_obj, block_tag)) {
                        Ok(w) => waiters.push(w),
                        Err(_) => return FeeBatchFetchOutcome::BatchError,
                    }
                }
                match batch.send().await {
                    Ok(()) => {
                        let mut outcomes = Vec::with_capacity(waiters.len());
                        for w in waiters {
                            match w.await {
                                Ok(hex_str) => outcomes.push(FeeItemFetchOutcome::Ok(hex_str)),
                                Err(e) => {
                                    let msg = e.to_string().to_lowercase();
                                    if msg.contains("timeout") {
                                        outcomes.push(FeeItemFetchOutcome::Timeout);
                                    } else {
                                        outcomes.push(FeeItemFetchOutcome::RpcError);
                                    }
                                }
                            }
                        }
                        FeeBatchFetchOutcome::Responses(outcomes)
                    }
                    Err(e) => {
                        let msg = e.to_string().to_lowercase();
                        if msg.contains("timeout") {
                            FeeBatchFetchOutcome::BatchTimeout
                        } else {
                            FeeBatchFetchOutcome::BatchError
                        }
                    }
                }
            },
        )
        .await;

    for ((bnum, _bhash, pool_addr, _target_addr, _data), fee_val) in fee_succeeded_rows {
        if let Some(base_p) = pool_params.get(&pool_addr) {
            if fee_val != base_p.fee_bps_or_pips {
                stage_a_dynamic_fee_changes_detected += 1;
            }
        }
        historical_fees.insert((bnum, pool_addr), fee_val);
    }
    let stage_a_dynamic_fee_succeeded = historical_fees.len();
    let stage_a_dynamic_fee_unavailable = fee_pending_rows.len();
    let (stage_a_dynamic_fee_coverage_bps, stage_a_dynamic_fee_complete) =
        compute_fee_coverage_bps(stage_a_dynamic_fee_succeeded, stage_a_dynamic_fee_lookups);

    if !stage_a_dynamic_fee_complete {
        warn!(
            "ENFORCED EXECUTION GATE: dynamic fee coverage {} bps < 9900 bps ({}/{}); skipping Stage B historical evaluation",
            stage_a_dynamic_fee_coverage_bps,
            stage_a_dynamic_fee_succeeded,
            stage_a_dynamic_fee_lookups
        );
    }

    let span = to_block.saturating_sub(from_block).max(4);
    let early_cp = from_block + span / 5;
    let mid_cp = from_block + span / 2;
    let late_cp = from_block + (span * 4) / 5;
    let checkpoint_blocks = [early_cp, mid_cp, late_cp, to_block];
    let parity_blocks = [early_cp, mid_cp, to_block];

    for &(bnum, bhash, phash) in headers.iter().skip(1) {
        let mut block_evs = events_by_block.remove(&bnum).unwrap_or_default();
        block_evs.sort_by_key(|(tx_idx, log_idx, _)| (*tx_idx, *log_idx));
        let ordered_events: Vec<PoolLogEvent> =
            block_evs.into_iter().map(|(_, _, ev)| ev).collect();
        if let Err(e) = local_store.apply_block_logs(bnum, bhash, phash, ordered_events) {
            warn!("Stage A state reconstruction failed at block {bnum}: {e}");
            stage_a_state_reconstruction_ok = false;
            break;
        }
        stage_a_blocks_reconstructed += 1;

        if checkpoint_blocks.contains(&bnum) {
            for &rep in &rep_entries {
                if let Ok(rec) = local_store.usable_pool_state(&rep.pool_id.address, bnum) {
                    if let Some(st) = &rec.state {
                        reconstructed_checkpoints.insert((bnum, rep.pool_id.address), st.clone());
                        validation_targets.push((rep, bnum, bhash));
                    }
                }
            }
        }

        // Hard execution gate: skip Stage B historical evaluation if dynamic fee coverage < 99%.
        if !stage_a_dynamic_fee_complete {
            continue;
        }

        // Distinct-block Stage B: WETH borrow direction
        let wt0 = std::time::Instant::now();
        weth_hist.blocks_evaluated += 1;
        for &(leg1_entry, leg2_entry) in &routes {
            let Ok(rec1) = local_store.usable_pool_state(&leg1_entry.pool_id.address, bnum) else {
                weth_hist.incomplete_tick_or_unavailable_skips += weth_loans.len();
                continue;
            };
            let Ok(rec2) = local_store.usable_pool_state(&leg2_entry.pool_id.address, bnum) else {
                weth_hist.incomplete_tick_or_unavailable_skips += weth_loans.len();
                continue;
            };
            let (Some(s1), Some(s2)) = (rec1.state.as_ref(), rec2.state.as_ref()) else {
                weth_hist.incomplete_tick_or_unavailable_skips += weth_loans.len();
                continue;
            };
            let mut p1 = pool_params[&leg1_entry.pool_id.address];
            let mut p2 = pool_params[&leg2_entry.pool_id.address];
            if matches!(
                leg1_entry.pool_id.protocol,
                PoolProtocol::AerodromeCL | PoolProtocol::AerodromeV2
            ) {
                let Some(&f1) = historical_fees.get(&(bnum, leg1_entry.pool_id.address)) else {
                    weth_hist.incomplete_tick_or_unavailable_skips += weth_loans.len();
                    continue;
                };
                p1.fee_bps_or_pips = f1;
            }
            if matches!(
                leg2_entry.pool_id.protocol,
                PoolProtocol::AerodromeCL | PoolProtocol::AerodromeV2
            ) {
                let Some(&f2) = historical_fees.get(&(bnum, leg2_entry.pool_id.address)) else {
                    weth_hist.incomplete_tick_or_unavailable_skips += weth_loans.len();
                    continue;
                };
                p2.fee_bps_or_pips = f2;
            }
            let zfo1 = weth == p1.token0;
            let zfo2 = usdc == p2.token0;
            for &loan in &weth_loans {
                weth_hist.total_evaluations += 1;
                let Ok(q1) = quote_pool_local(s1, &p1, zfo1, loan) else {
                    weth_hist.incomplete_tick_or_unavailable_skips += 1;
                    continue;
                };
                if q1.amount_out == 0 {
                    weth_hist.prefilter_rejected += 1;
                    continue;
                }
                let Ok(q2) = quote_pool_local(s2, &p2, zfo2, q1.amount_out) else {
                    weth_hist.incomplete_tick_or_unavailable_skips += 1;
                    continue;
                };
                if q2.amount_out > loan {
                    weth_hist.positive_gross_candidates += 1;
                    if all_positive_gross_candidates.len() < 500 {
                        all_positive_gross_candidates.push((
                            "WETH",
                            bnum,
                            bhash,
                            leg1_entry,
                            leg2_entry,
                            weth,
                            usdc,
                            loan,
                            q1.amount_out,
                            q2.amount_out,
                        ));
                    }
                    let key_exists = weth_hist_candidates.iter().any(|c| {
                        block_tercile(c.0, from_block, to_block)
                            == block_tercile(bnum, from_block, to_block)
                            && c.2.pool_id.address == leg1_entry.pool_id.address
                            && c.3.pool_id.address == leg2_entry.pool_id.address
                            && c.6 == loan
                    });
                    if !key_exists && weth_hist_candidates.len() < 60 {
                        weth_hist_candidates.push((
                            bnum,
                            bhash,
                            leg1_entry,
                            leg2_entry,
                            weth,
                            usdc,
                            loan,
                            q1.amount_out,
                            q2.amount_out,
                        ));
                    }
                } else {
                    weth_hist.prefilter_rejected += 1;
                }
            }
        }
        weth_hist.wall_ms += wt0.elapsed().as_millis() as u64;

        // Distinct-block Stage B: USDC borrow direction
        let ut0 = std::time::Instant::now();
        usdc_hist.blocks_evaluated += 1;
        for &(leg1_entry, leg2_entry) in &routes {
            let Ok(rec1) = local_store.usable_pool_state(&leg1_entry.pool_id.address, bnum) else {
                usdc_hist.incomplete_tick_or_unavailable_skips += usdc_loans.len();
                continue;
            };
            let Ok(rec2) = local_store.usable_pool_state(&leg2_entry.pool_id.address, bnum) else {
                usdc_hist.incomplete_tick_or_unavailable_skips += usdc_loans.len();
                continue;
            };
            let (Some(s1), Some(s2)) = (rec1.state.as_ref(), rec2.state.as_ref()) else {
                usdc_hist.incomplete_tick_or_unavailable_skips += usdc_loans.len();
                continue;
            };
            let mut p1 = pool_params[&leg1_entry.pool_id.address];
            let mut p2 = pool_params[&leg2_entry.pool_id.address];
            if matches!(
                leg1_entry.pool_id.protocol,
                PoolProtocol::AerodromeCL | PoolProtocol::AerodromeV2
            ) {
                let Some(&f1) = historical_fees.get(&(bnum, leg1_entry.pool_id.address)) else {
                    usdc_hist.incomplete_tick_or_unavailable_skips += usdc_loans.len();
                    continue;
                };
                p1.fee_bps_or_pips = f1;
            }
            if matches!(
                leg2_entry.pool_id.protocol,
                PoolProtocol::AerodromeCL | PoolProtocol::AerodromeV2
            ) {
                let Some(&f2) = historical_fees.get(&(bnum, leg2_entry.pool_id.address)) else {
                    usdc_hist.incomplete_tick_or_unavailable_skips += usdc_loans.len();
                    continue;
                };
                p2.fee_bps_or_pips = f2;
            }
            let zfo1 = usdc == p1.token0;
            let zfo2 = weth == p2.token0;
            for &loan in &usdc_loans {
                usdc_hist.total_evaluations += 1;
                let Ok(q1) = quote_pool_local(s1, &p1, zfo1, loan) else {
                    usdc_hist.incomplete_tick_or_unavailable_skips += 1;
                    continue;
                };
                if q1.amount_out == 0 {
                    usdc_hist.prefilter_rejected += 1;
                    continue;
                }
                let Ok(q2) = quote_pool_local(s2, &p2, zfo2, q1.amount_out) else {
                    usdc_hist.incomplete_tick_or_unavailable_skips += 1;
                    continue;
                };
                if q2.amount_out > loan {
                    usdc_hist.positive_gross_candidates += 1;
                    if all_positive_gross_candidates.len() < 500 {
                        all_positive_gross_candidates.push((
                            "USDC",
                            bnum,
                            bhash,
                            leg1_entry,
                            leg2_entry,
                            usdc,
                            weth,
                            loan,
                            q1.amount_out,
                            q2.amount_out,
                        ));
                    }
                    let key_exists = usdc_hist_candidates.iter().any(|c| {
                        block_tercile(c.0, from_block, to_block)
                            == block_tercile(bnum, from_block, to_block)
                            && c.2.pool_id.address == leg1_entry.pool_id.address
                            && c.3.pool_id.address == leg2_entry.pool_id.address
                            && c.6 == loan
                    });
                    if !key_exists && usdc_hist_candidates.len() < 60 {
                        usdc_hist_candidates.push((
                            bnum,
                            bhash,
                            leg1_entry,
                            leg2_entry,
                            usdc,
                            weth,
                            loan,
                            q1.amount_out,
                            q2.amount_out,
                        ));
                    }
                } else {
                    usdc_hist.prefilter_rejected += 1;
                }
            }
        }
        usdc_hist.wall_ms += ut0.elapsed().as_millis() as u64;
    }

    // Validate reconstructed Stage A states against exact-block RPC reads at midpoint & end
    let mut stage_a_state_validation_checks = Vec::new();
    let mut stage_a_state_validation_matches = 0usize;
    let mut stage_a_state_validation_mismatches = 0usize;
    for &(rep, bnum, bhash) in &validation_targets {
        if let Some(local_st) = reconstructed_checkpoints.get(&(bnum, rep.pool_id.address)) {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let rpc_st = retry_async(cli.max_retries, "stage_a_validate_rpc_state", || async {
                fetch_pool_state_at_block(provider, &rep.pool_id, BlockId::Hash(bhash.into())).await
            })
            .await?;
            let mismatch_reason = compare_pool_states(local_st, &rpc_st);
            let matched = mismatch_reason.is_none();
            if matched {
                stage_a_state_validation_matches += 1;
            } else {
                stage_a_state_validation_mismatches += 1;
            }
            stage_a_state_validation_checks.push(StageAStateValidationCheck {
                block_number: bnum,
                block_hash: bhash,
                pool: rep.pool_id.address,
                protocol: rep.pool_id.protocol,
                matched,
                mismatch_reason,
            });
        }
    }
    let stage_a_wall_ms = stage_a_t0.elapsed().as_millis() as u64;

    // Stratify sampled positive-gross historical candidates across early/middle/late blocks,
    // both borrow directions, distinct pool pairs, multiple loan sizes, and near-boundary margins.
    let mut stratified_pool = Vec::new();
    for c in weth_hist_candidates {
        let terc = block_tercile(c.0, from_block, to_block);
        let margin_bps = ((c.8.saturating_sub(c.6)) * 10_000) / c.6.max(1);
        stratified_pool.push((
            terc,
            "WETH",
            c.2.pool_id.address,
            c.3.pool_id.address,
            c.6,
            margin_bps,
            ("WETH", c),
        ));
    }
    for c in usdc_hist_candidates {
        let terc = block_tercile(c.0, from_block, to_block);
        let margin_bps = ((c.8.saturating_sub(c.6)) * 10_000) / c.6.max(1);
        stratified_pool.push((
            terc,
            "USDC",
            c.2.pool_id.address,
            c.3.pool_id.address,
            c.6,
            margin_bps,
            ("USDC", c),
        ));
    }
    let sampled_candidates = select_stratified_candidates(&stratified_pool, 12);

    // Enforced 99% fee coverage gate: never report a completed valid historical evaluation when < 99%.
    if !stage_a_dynamic_fee_complete {
        warn!(
            "ENFORCED GATE: dynamic fee coverage {} bps < 9900 bps ({}/{}); marking historical evaluation BLOCKED_INCOMPLETE_FEE_COVERAGE",
            stage_a_dynamic_fee_coverage_bps,
            stage_a_dynamic_fee_succeeded,
            stage_a_dynamic_fee_lookups
        );
    }

    // Predetermined historical quote-parity checks independent of candidate profitability:
    // 3 terciles (early, middle, late) x 4 protocol families x 2 directions = 24 exact-block checks.
    let mut stage_b_predetermined_parity_checks = Vec::new();
    let mut stage_b_predetermined_parity_exact_matches = 0usize;
    let mut stage_b_predetermined_parity_mismatches = 0usize;
    let mut stage_b_parity_coverage = StageBParityCoverage::default();

    for (rep, bnum, bhash) in validation_targets.iter().copied() {
        if !parity_blocks.contains(&bnum) {
            continue;
        }
        let Some(local_st) = reconstructed_checkpoints.get(&(bnum, rep.pool_id.address)) else {
            continue;
        };
        let mut params = pool_params[&rep.pool_id.address];
        if matches!(
            rep.pool_id.protocol,
            PoolProtocol::AerodromeCL | PoolProtocol::AerodromeV2
        ) {
            let Some(&hist_fee) = historical_fees.get(&(bnum, rep.pool_id.address)) else {
                continue;
            };
            params.fee_bps_or_pips = hist_fee;
        }
        let terc = block_tercile(bnum, from_block, to_block).to_string();
        for (tin, tout, amt, dir_label) in [
            (weth, usdc, 50_000_000_000_000_000u128, "WETH->USDC"),
            (usdc, weth, 100_000_000u128, "USDC->WETH"),
        ] {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let report = retry_async(cli.max_retries, "predetermined_hist_parity", || async {
                validate_local_quote_against_rpc(
                    provider, &rep.leg, local_st, &params, tin, tout, amt, bnum, bhash,
                )
                .await
            })
            .await?;
            let is_exact = report.exact_match;
            if is_exact {
                stage_b_predetermined_parity_exact_matches += 1;
            } else {
                stage_b_predetermined_parity_mismatches += 1;
            }
            let record_bucket = |bucket: &mut ParityBucket, exact: bool| {
                bucket.checked += 1;
                if exact {
                    bucket.exact_matches += 1;
                } else {
                    bucket.mismatches += 1;
                }
            };
            record_bucket(
                stage_b_parity_coverage
                    .by_protocol
                    .entry(format!("{:?}", rep.pool_id.protocol))
                    .or_default(),
                is_exact,
            );
            record_bucket(
                stage_b_parity_coverage
                    .by_pool
                    .entry(format!("{:?}", rep.pool_id.address))
                    .or_default(),
                is_exact,
            );
            record_bucket(
                stage_b_parity_coverage
                    .by_borrow_direction
                    .entry(dir_label.to_string())
                    .or_default(),
                is_exact,
            );
            record_bucket(
                stage_b_parity_coverage
                    .by_block_tercile
                    .entry(terc.clone())
                    .or_default(),
                is_exact,
            );
            stage_b_predetermined_parity_checks.push(report);
        }
    }

    let mut stage_b_rpc_candidate_checks = Vec::new();
    let mut stage_b_rpc_exact_matches = 0usize;
    let mut stage_b_rpc_mismatches = 0usize;
    let mut stage_b_rpc_positive_gross_confirmed = 0usize;
    let mut stage_b_rpc_failures = 0usize;
    let mut stage_b_rpc_skipped_dependency = 0usize;

    for (
        borrow_asset,
        (bnum, bhash, leg1_entry, leg2_entry, borrow_tok, inter_tok, loan, local_out1, local_out2),
    ) in sampled_candidates
    {
        let bid = BlockId::Hash(bhash.into());
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let q1_res = retry_async(cli.max_retries, "stage_b_rpc_leg1", || async {
            quote_leg_at_block(provider, &leg1_entry.leg, borrow_tok, inter_tok, loan, bid).await
        })
        .await
        .map_err(|e| e.to_string());

        let q2_res = match &q1_res {
            Ok(out1) => {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                Some(
                    retry_async(cli.max_retries, "stage_b_rpc_leg2", || async {
                        quote_leg_at_block(
                            provider,
                            &leg2_entry.leg,
                            inter_tok,
                            borrow_tok,
                            *out1,
                            bid,
                        )
                        .await
                    })
                    .await
                    .map_err(|e| e.to_string()),
                )
            }
            Err(_) => None,
        };

        let check = evaluate_rpc_candidate_parity(
            bnum,
            bhash,
            borrow_asset,
            leg1_entry.pool_id.address,
            leg2_entry.pool_id.address,
            loan,
            local_out1,
            local_out2,
            q1_res,
            q2_res,
        );
        match check.status.as_str() {
            "EXACT_MATCH_POSITIVE_GROSS" => {
                stage_b_rpc_exact_matches += 1;
                stage_b_rpc_positive_gross_confirmed += 1;
            }
            "EXACT_MATCH_NOT_POSITIVE_GROSS" => {
                stage_b_rpc_exact_matches += 1;
            }
            "QUOTE_MISMATCH" => {
                stage_b_rpc_mismatches += 1;
                if check.rpc_positive_gross {
                    stage_b_rpc_positive_gross_confirmed += 1;
                }
            }
            "LEG1_RPC_FAILED_SKIPPED_DEPENDENCY" => {
                stage_b_rpc_failures += 1;
                stage_b_rpc_skipped_dependency += 1;
            }
            _ => {
                stage_b_rpc_failures += 1;
            }
        }
        let terc = block_tercile(bnum, from_block, to_block).to_string();
        let record_bucket = |bucket: &mut ParityBucket, status: &str| {
            bucket.checked += 1;
            match status {
                "EXACT_MATCH_POSITIVE_GROSS" | "EXACT_MATCH_NOT_POSITIVE_GROSS" => {
                    bucket.exact_matches += 1;
                }
                "QUOTE_MISMATCH" => {
                    bucket.mismatches += 1;
                }
                "LEG1_RPC_FAILED_SKIPPED_DEPENDENCY" => {
                    bucket.rpc_failures += 1;
                    bucket.skipped_dependency += 1;
                }
                _ => {
                    bucket.rpc_failures += 1;
                }
            }
        };
        record_bucket(
            stage_b_parity_coverage
                .by_protocol
                .entry(format!("{:?}", leg1_entry.pool_id.protocol))
                .or_default(),
            check.status.as_str(),
        );
        record_bucket(
            stage_b_parity_coverage
                .by_protocol
                .entry(format!("{:?}", leg2_entry.pool_id.protocol))
                .or_default(),
            check.status.as_str(),
        );
        record_bucket(
            stage_b_parity_coverage
                .by_pool
                .entry(format!("{:?}", leg1_entry.pool_id.address))
                .or_default(),
            check.status.as_str(),
        );
        record_bucket(
            stage_b_parity_coverage
                .by_pool
                .entry(format!("{:?}", leg2_entry.pool_id.address))
                .or_default(),
            check.status.as_str(),
        );
        record_bucket(
            stage_b_parity_coverage
                .by_borrow_direction
                .entry(borrow_asset.to_string())
                .or_default(),
            check.status.as_str(),
        );
        record_bucket(
            stage_b_parity_coverage
                .by_block_tercile
                .entry(terc)
                .or_default(),
            check.status.as_str(),
        );
        stage_b_rpc_candidate_checks.push(check);
    }

    // 4. Separate Repeated-Baseline-State CPU Microbenchmark (NOT historical replay)
    let cpu_t0 = std::time::Instant::now();
    let mut cpu_evals = 0usize;
    for _pass in 0..100 {
        for &(leg1_entry, leg2_entry) in &routes {
            let s1 = &pool_states[&leg1_entry.pool_id.address];
            let p1 = &pool_params[&leg1_entry.pool_id.address];
            let s2 = &pool_states[&leg2_entry.pool_id.address];
            let p2 = &pool_params[&leg2_entry.pool_id.address];
            let zfo1 = weth == p1.token0;
            let zfo2 = usdc == p2.token0;
            for &loan in &weth_loans {
                cpu_evals += 1;
                if let Ok(q1) = quote_pool_local(s1, p1, zfo1, loan) {
                    if q1.amount_out > 0 {
                        let _ = quote_pool_local(s2, p2, zfo2, q1.amount_out);
                    }
                }
            }
        }
    }
    let cpu_wall_ms = cpu_t0.elapsed().as_millis().max(1) as u64;
    let cpu_microbenchmark_repeated_state = CpuMicrobenchmarkReport {
        description:
            "Repeated-baseline-state CPU throughput microbenchmark (not historical replay)"
                .to_string(),
        routes_count: routes.len(),
        passes: 100,
        total_evaluations: cpu_evals,
        wall_ms: cpu_wall_ms,
        evals_per_sec: ((cpu_evals as u128 * 1000) / cpu_wall_ms as u128) as u64,
    };

    // 5. Multi-batch JSON-RPC batch-size benchmark (20 batches each at 10, 20, 50, 100)
    // Skip when running a dedicated candidate-economics audit to conserve RPC rate-limit budget.
    let mut batch_benchmarks = Vec::new();
    if cli.audit_candidates_out.is_none() {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        for &(bs, total) in &[(10usize, 200usize), (20, 400), (50, 1000), (100, 2000)] {
            let stats = benchmark_header_batch_size(provider, from_block, total, bs).await?;
            batch_benchmarks.push(stats);
        }
    }

    let expected_blocks = headers.len().saturating_sub(1);
    let historical_evaluation_status =
        compute_historical_evaluation_status(HistoricalEvaluationGateInput {
            header_continuity_ok: stage_a_continuity_ok,
            state_reconstruction_ok: stage_a_state_reconstruction_ok,
            blocks_reconstructed: stage_a_blocks_reconstructed,
            expected_blocks,
            fee_complete: stage_a_dynamic_fee_complete,
            state_checks_total: stage_a_state_validation_checks.len(),
            expected_state_checks: EXPECTED_STAGE_A_STATE_CHECKS,
            state_mismatches: stage_a_state_validation_mismatches,
            predetermined_parity_checked: stage_b_predetermined_parity_checks.len(),
            expected_predetermined_parity_checks: EXPECTED_PREDETERMINED_PARITY_CHECKS,
            parity_mismatches: stage_b_predetermined_parity_mismatches + stage_b_rpc_mismatches,
            parity_rpc_failures: stage_b_rpc_failures,
            parity_skipped_dependency: stage_b_rpc_skipped_dependency,
        })
        .to_string();

    let report = SmokeBenchmarkReport {
        chain_id: BASE_CHAIN_ID,
        from_block,
        to_block,
        block_count: to_block - from_block + 1,
        rpc_url_redacted: redact_url_credentials(&cli.rpc_url),
        historical_evaluation_status,
        validated_pool_count: entries.len(),
        identity_cache_stats,
        parity_reports,
        parity_skipped_incomplete_ticks,
        parity_exact_matches,
        parity_max_diff_bps_x100,
        batch_benchmarks,
        stage_a_header_batches,
        stage_a_headers_verified: headers.len(),
        stage_a_continuity_ok,
        stage_a_get_logs_calls,
        stage_a_total_logs,
        stage_a_decoded_events,
        stage_a_blocks_reconstructed,
        stage_a_state_reconstruction_ok,
        stage_a_state_validation_checks,
        stage_a_state_validation_matches,
        stage_a_state_validation_mismatches,
        stage_a_dynamic_fee_lookups,
        stage_a_dynamic_fee_succeeded,
        stage_a_dynamic_fee_changes_detected,
        stage_a_dynamic_fee_unavailable,
        stage_a_dynamic_fee_coverage_bps,
        stage_a_dynamic_fee_complete,
        stage_a_dynamic_fee_failures,
        stage_a_wall_ms,
        stage_b_historical_weth_borrow: weth_hist,
        stage_b_historical_usdc_borrow: usdc_hist,
        stage_b_predetermined_parity_checks,
        stage_b_predetermined_parity_exact_matches,
        stage_b_predetermined_parity_mismatches,
        stage_b_rpc_candidate_checks,
        stage_b_rpc_exact_matches,
        stage_b_rpc_mismatches,
        stage_b_rpc_positive_gross_confirmed,
        stage_b_rpc_failures,
        stage_b_rpc_skipped_dependency,
        stage_b_parity_coverage,
        cpu_microbenchmark_repeated_state,
    };

    let json = serde_json::to_string_pretty(&report)?;
    let out_path = cli
        .benchmark_out
        .clone()
        .unwrap_or_else(|| PathBuf::from("reports/phase_0_8_0_2_2_smoke_benchmark.json"));
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(&out_path, &json)?;

    if let Some(audit_out_path) = cli.audit_candidates_out.as_ref() {
        let mut balancer_cache: HashMap<u64, Option<U256>> = HashMap::new();
        let mut base_fee_cache: HashMap<u64, (Option<B256>, Option<B256>, Option<u128>)> =
            HashMap::new();
        let mut l1_fee_cache: HashMap<u64, Option<u128>> = HashMap::new();
        let mut ref_rate_cache: HashMap<u64, Option<u128>> = HashMap::new();
        let oracle_addr = Address::from_str(BASE_GAS_PRICE_ORACLE_ADDRESS)?;
        let oracle = IGasPriceOracleCost::new(oracle_addr, provider);
        let synthetic_452 = Bytes::from(vec![0xaa_u8; 452]);

        let fetch_header_info = |bnum: u64| {
            let p = provider;
            let max_r = cli.max_retries;
            async move {
                let blk = retry_async(max_r, "audit_get_block_header", || async {
                    p.get_block_by_number(bnum.into(), false.into())
                        .await?
                        .with_context(|| format!("block {bnum} missing"))
                })
                .await;
                match blk {
                    Ok(b) => (
                        Some(b.header.hash),
                        Some(b.header.parent_hash),
                        b.header.base_fee_per_gas.map(|v| v as u128),
                    ),
                    Err(_) => (None, None, None),
                }
            }
        };

        let mut audit_entries = Vec::with_capacity(all_positive_gross_candidates.len());
        let mut obs_rpc_both_legs_exact_matches = 0usize;
        let mut obs_rpc_mismatches = 0usize;
        let mut obs_rpc_failures = 0usize;
        let mut obs_positive_net_at_0_gwei = 0usize;
        let mut obs_positive_net_at_0_001_gwei = 0usize;
        let mut obs_positive_net_at_0_01_gwei = 0usize;
        let mut obs_negative_net_at_0_001_gwei = 0usize;
        let mut obs_incomplete_cost_evidence = 0usize;
        let mut next_spread_survived_count = 0usize;
        let mut next_spread_closed_count = 0usize;
        let mut next_positive_net_at_0_001_gwei = 0usize;
        let mut next_negative_net_at_0_001_gwei = 0usize;
        let mut next_incomplete_cost_evidence = 0usize;

        for (
            idx,
            &(
                borrow_asset,
                bnum,
                bhash,
                leg1_entry,
                leg2_entry,
                borrow_tok,
                inter_tok,
                loan,
                local_out1,
                local_out2,
            ),
        ) in all_positive_gross_candidates.iter().enumerate()
        {
            let next_bnum = bnum + 1;

            // Header info (actual baseFeePerGas & parent hash continuity)
            if !base_fee_cache.contains_key(&bnum) {
                let info = fetch_header_info(bnum).await;
                base_fee_cache.insert(bnum, info);
            }
            if !base_fee_cache.contains_key(&next_bnum) {
                let info = fetch_header_info(next_bnum).await;
                base_fee_cache.insert(next_bnum, info);
            }
            let (_obs_h, _obs_ph, obs_base_fee) = base_fee_cache[&bnum];
            let (next_h, next_ph, next_base_fee) = base_fee_cache[&next_bnum];
            let next_parent_hash_ok = next_ph == Some(bhash);

            // Historical Balancer flash-loan fee percentage
            if !balancer_cache.contains_key(&bnum) {
                let ev = resolve_balancer_financing(provider, bnum, bhash, cli.max_retries).await;
                let pct = match ev.fee_evidence {
                    FinancingFeeEvidence::VerifiedOnChain { fee_bps, .. } => {
                        Some(U256::from(fee_bps) * U256::from(100_000_000_000_000u128))
                    }
                    FinancingFeeEvidence::AssumedScenario { .. }
                    | FinancingFeeEvidence::Unknown { .. } => None,
                };
                balancer_cache.insert(bnum, pct);
            }
            if !balancer_cache.contains_key(&next_bnum) {
                if let Some(nh) = next_h {
                    let ev =
                        resolve_balancer_financing(provider, next_bnum, nh, cli.max_retries).await;
                    let pct = match ev.fee_evidence {
                        FinancingFeeEvidence::VerifiedOnChain { fee_bps, .. } => {
                            Some(U256::from(fee_bps) * U256::from(100_000_000_000_000u128))
                        }
                        FinancingFeeEvidence::AssumedScenario { .. }
                        | FinancingFeeEvidence::Unknown { .. } => None,
                    };
                    balancer_cache.insert(next_bnum, pct);
                } else {
                    balancer_cache.insert(next_bnum, None);
                }
            }
            let obs_bal_pct = balancer_cache[&bnum];
            let next_bal_pct = balancer_cache[&next_bnum];

            // Historical Base L1 data fee estimate (452-byte synthetic calldata)
            if !l1_fee_cache.contains_key(&bnum) {
                let l1 = retry_async(cli.max_retries, "audit_get_l1_fee_obs", || async {
                    Ok(oracle
                        .getL1Fee(synthetic_452.clone())
                        .block(BlockId::Hash(bhash.into()))
                        .call()
                        .await?
                        ._0)
                })
                .await
                .ok()
                .and_then(|v| u128::try_from(v).ok());
                l1_fee_cache.insert(bnum, l1);
            }
            if !l1_fee_cache.contains_key(&next_bnum) {
                let l1 = if let Some(nh) = next_h {
                    retry_async(cli.max_retries, "audit_get_l1_fee_next", || async {
                        Ok(oracle
                            .getL1Fee(synthetic_452.clone())
                            .block(BlockId::Hash(nh.into()))
                            .call()
                            .await?
                            ._0)
                    })
                    .await
                    .ok()
                    .and_then(|v| u128::try_from(v).ok())
                } else {
                    None
                };
                l1_fee_cache.insert(next_bnum, l1);
            }
            let obs_l1_fee = l1_fee_cache[&bnum];
            let next_l1_fee = l1_fee_cache[&next_bnum];

            // Observation-block exact RPC quotes (both legs)
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            let obs_q1 = retry_async(cli.max_retries, "audit_obs_leg1", || async {
                quote_leg_at_block(
                    provider,
                    &leg1_entry.leg,
                    borrow_tok,
                    inter_tok,
                    loan,
                    BlockId::Hash(bhash.into()),
                )
                .await
            })
            .await;

            let obs_q2 = match &obs_q1 {
                Ok(out1) => {
                    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                    Some(
                        retry_async(cli.max_retries, "audit_obs_leg2", || async {
                            quote_leg_at_block(
                                provider,
                                &leg2_entry.leg,
                                inter_tok,
                                borrow_tok,
                                *out1,
                                BlockId::Hash(bhash.into()),
                            )
                            .await
                        })
                        .await,
                    )
                }
                Err(_) => None,
            };

            let (obs_rpc_leg1_out, obs_rpc_leg2_out) = match (&obs_q1, &obs_q2) {
                (Ok(o1), Some(Ok(o2))) => (Some(*o1), Some(*o2)),
                (Ok(o1), _) => (Some(*o1), None),
                _ => (None, None),
            };
            let obs_leg1_exact_match = obs_rpc_leg1_out == Some(local_out1);
            let obs_leg2_exact_match = obs_rpc_leg2_out == Some(local_out2);
            let obs_rpc_positive_gross = obs_rpc_leg2_out.map(|o2| o2 > loan).unwrap_or(false);
            let obs_gross_spread_borrow_unit =
                obs_rpc_leg2_out.map(|o2| (o2 as i128) - (loan as i128));
            if obs_rpc_leg1_out.is_none() || obs_rpc_leg2_out.is_none() {
                obs_rpc_failures += 1;
            } else if obs_leg1_exact_match && obs_leg2_exact_match {
                obs_rpc_both_legs_exact_matches += 1;
            } else {
                obs_rpc_mismatches += 1;
            }

            // Reference USDC/ETH rate at exact block b for USDC-borrow cost conversion
            let obs_ref_usdc_per_eth_e6 = if borrow_asset == "USDC" {
                if let Some(&cached) = ref_rate_cache.get(&bnum) {
                    cached
                } else {
                    let mut rates = Vec::new();
                    let sample_weth = 50_000_000_000_000_000u128; // 0.05 WETH
                    for entry in &entries {
                        if matches!(
                            entry.pool_id.protocol,
                            PoolProtocol::UniswapV3
                                | PoolProtocol::AerodromeV2
                                | PoolProtocol::UniswapV2
                        ) {
                            if let Ok(usdc_out) =
                                retry_async(cli.max_retries, "audit_ref_rate_quote", || async {
                                    quote_leg_at_block(
                                        provider,
                                        &entry.leg,
                                        weth,
                                        usdc,
                                        sample_weth,
                                        BlockId::Hash(bhash.into()),
                                    )
                                    .await
                                })
                                .await
                            {
                                rates.push(usdc_out.saturating_mul(20)); // scale 0.05 -> 1.0 WETH
                            }
                            if rates.len() >= 3 {
                                break;
                            }
                        }
                    }
                    rates.sort_unstable();
                    let med = if rates.is_empty() {
                        None
                    } else {
                        Some(rates[rates.len() / 2])
                    };
                    ref_rate_cache.insert(bnum, med);
                    med
                }
            } else {
                None
            };

            let (obs_scenarios, obs_primary_verdict) = evaluate_candidate_cost_scenario(
                borrow_asset,
                loan,
                obs_rpc_leg2_out,
                obs_base_fee,
                obs_bal_pct,
                obs_l1_fee,
                obs_ref_usdc_per_eth_e6,
                false,
            );
            if obs_scenarios.is_empty() {
                obs_incomplete_cost_evidence += 1;
            } else {
                if obs_scenarios[0].pre_tax_net_borrow_unit > 0 {
                    obs_positive_net_at_0_gwei += 1;
                }
                if obs_scenarios[1].pre_tax_net_borrow_unit > 0 {
                    obs_positive_net_at_0_001_gwei += 1;
                } else {
                    obs_negative_net_at_0_001_gwei += 1;
                }
                if obs_scenarios[2].pre_tax_net_borrow_unit > 0 {
                    obs_positive_net_at_0_01_gwei += 1;
                }
            }

            // Next-block exact RPC quotes (both legs), gated on parent_hash continuity
            let (next_rpc_leg1_out, next_rpc_leg2_out) = if next_parent_hash_ok {
                if let Some(nh) = next_h {
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                    let nq1 = retry_async(cli.max_retries, "audit_next_leg1", || async {
                        quote_leg_at_block(
                            provider,
                            &leg1_entry.leg,
                            borrow_tok,
                            inter_tok,
                            loan,
                            BlockId::Hash(nh.into()),
                        )
                        .await
                    })
                    .await;
                    match nq1 {
                        Ok(o1) => {
                            tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                            let nq2 = retry_async(cli.max_retries, "audit_next_leg2", || async {
                                quote_leg_at_block(
                                    provider,
                                    &leg2_entry.leg,
                                    inter_tok,
                                    borrow_tok,
                                    o1,
                                    BlockId::Hash(nh.into()),
                                )
                                .await
                            })
                            .await;
                            (Some(o1), nq2.ok())
                        }
                        Err(_) => (None, None),
                    }
                } else {
                    (None, None)
                }
            } else {
                (None, None)
            };
            let next_gross_spread_borrow_unit =
                next_rpc_leg2_out.map(|o2| (o2 as i128) - (loan as i128));
            let spread_survived_next_block = next_rpc_leg2_out.map(|o2| o2 > loan).unwrap_or(false);
            if next_rpc_leg2_out.is_some() {
                if spread_survived_next_block {
                    next_spread_survived_count += 1;
                } else {
                    next_spread_closed_count += 1;
                }
            }
            let (next_scenarios, next_primary_verdict) = evaluate_candidate_cost_scenario(
                borrow_asset,
                loan,
                next_rpc_leg2_out,
                next_base_fee,
                next_bal_pct,
                next_l1_fee,
                obs_ref_usdc_per_eth_e6,
                true,
            );
            match next_primary_verdict.as_str() {
                "POSITIVE_NET_SCENARIO" => next_positive_net_at_0_001_gwei += 1,
                "NEGATIVE_NET_AFTER_COSTS" => next_negative_net_at_0_001_gwei += 1,
                "INCOMPLETE_COST_EVIDENCE" => next_incomplete_cost_evidence += 1,
                _ => {}
            }

            audit_entries.push(CandidateEconomicsAuditEntry {
                index: idx,
                block_number: bnum,
                block_hash: bhash,
                borrow_asset: borrow_asset.to_string(),
                leg1_pool: leg1_entry.pool_id.address,
                leg2_pool: leg2_entry.pool_id.address,
                loan_amount_unit: loan,
                local_leg1_out: local_out1,
                local_leg2_out: local_out2,
                obs_rpc_leg1_out,
                obs_rpc_leg2_out,
                obs_leg1_exact_match,
                obs_leg2_exact_match,
                obs_rpc_positive_gross,
                obs_gross_spread_borrow_unit,
                obs_base_fee_per_gas_wei: obs_base_fee,
                obs_balancer_fee_pct_e18: obs_bal_pct.map(|v| v.to_string()),
                obs_balancer_fee_source: if obs_bal_pct.is_some() {
                    "HISTORICAL_ONCHAIN_CALL".to_string()
                } else {
                    "UNKNOWN".to_string()
                },
                obs_l1_fee_eth_wei: obs_l1_fee,
                obs_l1_fee_source: if obs_l1_fee.is_some() {
                    "ESTIMATED_ORACLE_SYNTHETIC_452B_CALLDATA".to_string()
                } else {
                    "UNKNOWN".to_string()
                },
                obs_ref_usdc_per_eth_e6,
                obs_ref_rate_source: obs_ref_usdc_per_eth_e6
                    .map(|_| "EXACT_BLOCK_POOL_QUOTES_MEDIAN".to_string()),
                obs_scenarios,
                obs_primary_verdict,
                next_block_number: next_bnum,
                next_block_hash: next_h,
                next_parent_hash_ok,
                next_rpc_leg1_out,
                next_rpc_leg2_out,
                next_gross_spread_borrow_unit,
                spread_survived_next_block,
                next_base_fee_per_gas_wei: next_base_fee,
                next_balancer_fee_pct_e18: next_bal_pct.map(|v| v.to_string()),
                next_l1_fee_eth_wei: next_l1_fee,
                next_scenarios,
                next_primary_verdict,
            });
        }

        let audit_report = CandidateEconomicsAuditReport {
            chain_id: BASE_CHAIN_ID,
            from_block,
            to_block,
            rpc_url_redacted: redact_url_credentials(&cli.rpc_url),
            cost_disclosure: "SCENARIO_ESTIMATE: historical Balancer fee and block baseFeePerGas are read at exact blocks; Base L1 data fee is estimated via GasPriceOracle.getL1Fee on synthetic 452-byte calldata; L2 execution fee uses assumed 300,000 gas at 0, 0.001, and 0.01 gwei priority-fee scenarios; conservative 31.2% tax applied when pre-tax net > 0. No actual transaction was submitted.".to_string(),
            scenario_gas_units: SCENARIO_GAS_UNITS,
            total_positive_gross_candidates: audit_entries.len(),
            obs_rpc_both_legs_exact_matches,
            obs_rpc_mismatches,
            obs_rpc_failures,
            obs_positive_net_at_0_gwei,
            obs_positive_net_at_0_001_gwei,
            obs_positive_net_at_0_01_gwei,
            obs_negative_net_at_0_001_gwei,
            obs_incomplete_cost_evidence,
            next_spread_survived_count,
            next_spread_closed_count,
            next_positive_net_at_0_001_gwei,
            next_negative_net_at_0_001_gwei,
            next_incomplete_cost_evidence,
            research_limitations: vec![
                "Limited pool universe: 12 validated pools and 132 directional routes; not the entire Base market.".to_string(),
                "Limited state checkpoints: 16 state checks across four checkpoints and four representative protocol families.".to_string(),
                "Limited predetermined parity: 24 checks across selected blocks, pools, directions, and input sizes.".to_string(),
                format!(
                    "Candidate parity coverage: {obs_rpc_both_legs_exact_matches}/{} positive-gross candidates matched RPC on both legs at observation block.",
                    audit_entries.len()
                ),
                "No realized execution evidence: scenario costs and next-block quotes do not establish transaction inclusion, ordering victory, or realized net profit.".to_string(),
            ],
            candidates: audit_entries,
        };
        let audit_json = serde_json::to_string_pretty(&audit_report)?;
        if let Some(parent) = audit_out_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        std::fs::write(audit_out_path, &audit_json)?;
        info!(
            "Candidate economics audit written to {}: {} candidates, {}/{} exact obs matches, next-block survived={}, closed={}",
            audit_out_path.display(),
            audit_report.total_positive_gross_candidates,
            audit_report.obs_rpc_both_legs_exact_matches,
            audit_report.total_positive_gross_candidates,
            audit_report.next_spread_survived_count,
            audit_report.next_spread_closed_count
        );
    }
    println!("{json}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_cli_args_range_and_resume() {
        let cli = parse_cli_args([
            "phase_0_8_research",
            "--from-block",
            "1000",
            "--to-block",
            "1050",
            "--pace-ms",
            "100",
            "--chunk-size",
            "10",
            "--window-blocks",
            "25",
            "--checkpoint-dir",
            "./cp",
            "--resume",
        ])
        .unwrap();
        assert_eq!(cli.from_block, Some(1000));
        assert_eq!(cli.to_block, Some(1050));
        assert_eq!(cli.chunk_size, 10);
        assert_eq!(cli.window_blocks, 25);
        assert!(cli.resume);
        assert!(parse_cli_args([
            "phase_0_8_research",
            "--from-block",
            "1050",
            "--to-block",
            "1000"
        ])
        .is_err());
    }

    #[test]
    fn test_directional_routes_and_pool_validation() {
        let weth = Address::from_str(WETH_BASE).unwrap();
        let usdc = Address::from_str(USDC_BASE).unwrap();

        let p1 = DiscoveredPoolEntry {
            label: "UniV2".to_string(),
            pool_id: PoolId::new(
                BASE_CHAIN_ID,
                Address::repeat_byte(0x11),
                PoolProtocol::UniswapV2,
                weth,
                usdc,
                Some(30),
                None,
                None,
                None,
            )
            .unwrap(),
            leg: VerifiedSwapLeg {
                pool: Address::repeat_byte(0x11),
                protocol: PoolProtocol::UniswapV2,
                router_or_quoter: Address::repeat_byte(0x21),
                factory: Address::repeat_byte(0x31),
                fee_or_tick_spacing: 0,
                stable: false,
            },
        };
        let p2 = DiscoveredPoolEntry {
            label: "UniV3(500)".to_string(),
            pool_id: PoolId::new(
                BASE_CHAIN_ID,
                Address::repeat_byte(0x12),
                PoolProtocol::UniswapV3,
                weth,
                usdc,
                None,
                Some(500),
                None,
                Some(10),
            )
            .unwrap(),
            leg: VerifiedSwapLeg {
                pool: Address::repeat_byte(0x12),
                protocol: PoolProtocol::UniswapV3,
                router_or_quoter: Address::repeat_byte(0x22),
                factory: Address::repeat_byte(0x32),
                fee_or_tick_spacing: 500,
                stable: false,
            },
        };

        let routes = build_directional_routes(&[p1.clone(), p2], weth, usdc);
        assert_eq!(routes.len(), 4);
        assert_eq!(
            routes
                .iter()
                .filter(|(r, _)| r.borrow_token == weth)
                .count(),
            2
        );
        assert_eq!(
            routes
                .iter()
                .filter(|(r, _)| r.borrow_token == usdc)
                .count(),
            2
        );

        let dust_v2 = ProtocolPoolState::UniswapV2 {
            reserve0: 1_000,
            reserve1: 1_000,
            block_timestamp_last: 1,
        };
        assert!(validate_pool_state_for_research(&p1.pool_id, &dust_v2, weth, usdc).is_err());

        let healthy_v2 = ProtocolPoolState::UniswapV2 {
            reserve0: 1_000_000_000_000_000_000,
            reserve1: 3_000_000_000,
            block_timestamp_last: 1,
        };
        assert!(validate_pool_state_for_research(&p1.pool_id, &healthy_v2, weth, usdc).is_ok());
    }

    #[test]
    fn test_checkpoint_save_and_resume_roundtrip() {
        let dir =
            std::env::temp_dir().join(format!("cryp_phase_0_8_0_1_cp_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let baseline = CheckpointBaseline {
            chain_id: BASE_CHAIN_ID,
            baseline_block: 100,
            baseline_block_hash: B256::repeat_byte(0xaa),
            requested_to_block: 103,
            collection_config: CollectionConfigSnapshot::current(),
            initial_pools: vec![],
            registry_report: RouteRegistryReport {
                chain_id: BASE_CHAIN_ID,
                baseline_block: 100,
                attempted_factory_lookups: 12,
                failed_factory_lookups: 0,
                factory_lookup_complete: true,
                discovered_nonzero_pools: 0,
                identity_validation_passed: 0,
                identity_validation_failed: 0,
                identity_validation_complete: true,
                baseline_state_fetch_passed: 0,
                baseline_state_fetch_failed: 0,
                baseline_state_fetch_complete: true,
                liquidity_and_tick_validation_passed: 0,
                liquidity_and_tick_validation_excluded: 0,
                registry_fully_complete: true,
                validated_pools: vec![],
                excluded_pools: vec![],
                total_routes: 0,
                weth_borrowed_routes: 0,
                usdc_borrowed_routes: 0,
            },
        };
        save_checkpoint_baseline(&dir, &baseline).unwrap();

        let blk_101 = RecordedBlockData {
            block_number: 101,
            block_hash: B256::repeat_byte(0x01),
            parent_hash: B256::repeat_byte(0xaa),
            base_fee_per_gas_wei: Some(1_000_000),
            estimated_l1_fee_wei: Some(500_000),
            estimated_l1_fee_source: Some(CostSource::EstimatedGasPriceOracleCalldataOnly),
            financing: BlockFinancingEvidence {
                lender: "BalancerV2".to_string(),
                block_number: 101,
                block_hash: B256::repeat_byte(0x01),
                source_contract: Address::ZERO,
                fee_evidence: FinancingFeeEvidence::VerifiedOnChain {
                    fee_bps: 0,
                    source: "test".to_string(),
                },
            },
            events: vec![],
            recorded_quotes: vec![],
        };
        save_checkpoint_block(&dir, &blk_101).unwrap();

        let mut loaded_base = load_checkpoint_baseline(&dir).unwrap();
        assert_eq!(loaded_base, baseline);
        let loaded_blocks = load_checkpoint_blocks(&dir, 100, 103).unwrap();
        assert_eq!(loaded_blocks.len(), 1);
        assert_eq!(loaded_blocks.get(&101), Some(&blk_101));

        // Exact match succeeds
        validate_checkpoint_resume(
            &mut loaded_base,
            BASE_CHAIN_ID,
            100,
            B256::repeat_byte(0xaa),
            103,
            false,
            &CollectionConfigSnapshot::current(),
        )
        .unwrap();

        // Mismatched end block without --allow-extend-range fails
        assert!(validate_checkpoint_resume(
            &mut loaded_base,
            BASE_CHAIN_ID,
            100,
            B256::repeat_byte(0xaa),
            105,
            false,
            &CollectionConfigSnapshot::current(),
        )
        .is_err());

        // Mismatched baseline hash fails
        assert!(validate_checkpoint_resume(
            &mut loaded_base,
            BASE_CHAIN_ID,
            100,
            B256::repeat_byte(0xbb),
            103,
            false,
            &CollectionConfigSnapshot::current(),
        )
        .is_err());

        // Mismatched config fingerprint fails (fee tiers, schema version, route-gen version, policy version)
        let mut altered_cfg = CollectionConfigSnapshot::current();
        altered_cfg.uniswap_v3_fee_tiers.push(50);
        altered_cfg.config_fingerprint = altered_cfg.compute_fingerprint();
        assert!(validate_checkpoint_resume(
            &mut loaded_base,
            BASE_CHAIN_ID,
            100,
            B256::repeat_byte(0xaa),
            103,
            false,
            &altered_cfg,
        )
        .is_err());

        for mut v_cfg in [
            {
                let mut c = CollectionConfigSnapshot::current();
                c.checkpoint_schema_version += 1;
                c
            },
            {
                let mut c = CollectionConfigSnapshot::current();
                c.route_generation_version = "changed".to_string();
                c
            },
            {
                let mut c = CollectionConfigSnapshot::current();
                c.quote_collection_policy_version = "changed".to_string();
                c
            },
        ] {
            v_cfg.config_fingerprint = v_cfg.compute_fingerprint();
            assert_ne!(
                v_cfg.config_fingerprint,
                CollectionConfigSnapshot::current().config_fingerprint
            );
            assert!(validate_checkpoint_resume(
                &mut loaded_base,
                BASE_CHAIN_ID,
                100,
                B256::repeat_byte(0xaa),
                103,
                false,
                &v_cfg,
            )
            .is_err());
        }

        // Deliberate range extension succeeds when --allow-extend-range is true
        validate_checkpoint_resume(
            &mut loaded_base,
            BASE_CHAIN_ID,
            100,
            B256::repeat_byte(0xaa),
            105,
            true,
            &CollectionConfigSnapshot::current(),
        )
        .unwrap();
        assert_eq!(loaded_base.requested_to_block, 105);

        // Cached block parent-hash continuity check
        validate_cached_block_continuity(&blk_101, 101, Some(B256::repeat_byte(0xaa))).unwrap();
        assert!(
            validate_cached_block_continuity(&blk_101, 101, Some(B256::repeat_byte(0xff))).is_err()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_retry_classification_deterministic_vs_transient() {
        use alloy::transports::{RpcError, TransportErrorKind};
        // Structured alloy RpcError::ErrorResp classification
        let revert_rpc: RpcError<TransportErrorKind> = RpcError::ErrorResp(
            serde_json::from_value(serde_json::json!({
                "code": 3,
                "message": "execution reverted"
            }))
            .unwrap(),
        );
        assert_eq!(
            classify_rpc_error(&anyhow::Error::new(revert_rpc)),
            RpcErrorClass::EvmExecutionRevert
        );

        let rate_limit_rpc: RpcError<TransportErrorKind> = RpcError::ErrorResp(
            serde_json::from_value(serde_json::json!({
                "code": -32005,
                "message": "limit exceeded"
            }))
            .unwrap(),
        );
        assert_eq!(
            classify_rpc_error(&anyhow::Error::new(rate_limit_rpc)),
            RpcErrorClass::RateLimited
        );

        let http_503: RpcError<TransportErrorKind> = RpcError::Transport(
            TransportErrorKind::HttpError(alloy::transports::HttpError {
                status: 503,
                body: "service unavailable".to_string(),
            }),
        );
        assert_eq!(
            classify_rpc_error(&anyhow::Error::new(http_503)),
            RpcErrorClass::ServerFailure
        );

        // Ambiguous -32000 provider error with exact "execution reverted" message MUST remain Unknown
        let ambiguous_provider_rpc: RpcError<TransportErrorKind> = RpcError::ErrorResp(
            serde_json::from_value(serde_json::json!({
                "code": -32000,
                "message": "execution reverted"
            }))
            .unwrap(),
        );
        let amb_details = classify_rpc_error_details(&anyhow::Error::new(ambiguous_provider_rpc));
        assert_eq!(amb_details.class, RpcErrorClass::Unknown);
        assert_eq!(amb_details.json_rpc_code, Some(-32000));
        assert_eq!(amb_details.message, "execution reverted");

        // JSON-RPC -32603 Internal Error -> ServerFailure
        let internal_rpc: RpcError<TransportErrorKind> = RpcError::ErrorResp(
            serde_json::from_value(serde_json::json!({
                "code": -32603,
                "message": "internal error"
            }))
            .unwrap(),
        );
        assert_eq!(
            classify_rpc_error(&anyhow::Error::new(internal_rpc)),
            RpcErrorClass::ServerFailure
        );

        // DeserError -> MalformedResponse
        let deser_err: RpcError<TransportErrorKind> = RpcError::DeserError {
            err: serde_json::from_str::<serde_json::Value>("not-json").unwrap_err(),
            text: "not-json".to_string(),
        };
        assert_eq!(
            classify_rpc_error(&anyhow::Error::new(deser_err)),
            RpcErrorClass::MalformedResponse
        );

        // Custom IO timeout -> NetworkTimeoutOrConnection
        let io_timeout: RpcError<TransportErrorKind> = TransportErrorKind::custom(
            std::io::Error::new(std::io::ErrorKind::TimedOut, "request timed out"),
        );
        assert_eq!(
            classify_rpc_error(&anyhow::Error::new(io_timeout)),
            RpcErrorClass::NetworkTimeoutOrConnection
        );

        // Unknown errors remain explicitly Unknown (and are NOT treated as reverts)
        assert_eq!(
            classify_rpc_error(&anyhow::anyhow!("display error from split stream")),
            RpcErrorClass::Unknown
        );
        assert_eq!(
            classify_rpc_error(&anyhow::anyhow!("HTTP error 429 rate limit exceeded")),
            RpcErrorClass::Unknown
        );

        // Positive control: standard JSON-RPC code 3 -> EvmExecutionRevert, NOT retried
        let mut code3_calls = 0_usize;
        let code3_res: Result<()> = retry_async(3, "test_code3_revert", || {
            code3_calls += 1;
            async {
                let err: RpcError<TransportErrorKind> = RpcError::ErrorResp(
                    serde_json::from_value(serde_json::json!({
                        "code": 3,
                        "message": "execution reverted"
                    }))
                    .unwrap(),
                );
                Err(anyhow::Error::new(err))
            }
        })
        .await;
        assert!(code3_res.is_err());
        assert_eq!(code3_calls, 1);

        // Ambiguous -32000 with "execution reverted" MUST follow bounded retry path
        let mut amb_retry_calls = 0_usize;
        let amb_retry_res: Result<u64> = retry_async(2, "test_ambiguous_32000_retry", || {
            amb_retry_calls += 1;
            async move {
                if amb_retry_calls < 2 {
                    let err: RpcError<TransportErrorKind> = RpcError::ErrorResp(
                        serde_json::from_value(serde_json::json!({
                            "code": -32000,
                            "message": "execution reverted"
                        }))
                        .unwrap(),
                    );
                    return Err(anyhow::Error::new(err));
                }
                Ok(77)
            }
        })
        .await;
        assert_eq!(amb_retry_res.unwrap(), 77);
        assert_eq!(amb_retry_calls, 2);

        // Untyped string errors containing "execution reverted" or "getamountsout failed"
        // MUST remain Unknown and follow the bounded retry path.
        assert_eq!(
            classify_rpc_error(&anyhow::anyhow!("execution reverted")),
            RpcErrorClass::Unknown
        );
        assert_eq!(
            classify_rpc_error(&anyhow::anyhow!("AerodromeV2 getAmountsOut failed")),
            RpcErrorClass::Unknown
        );

        let mut untyped_revert_calls = 0_usize;
        let untyped_revert_res: Result<u64> = retry_async(2, "test_untyped_revert", || {
            untyped_revert_calls += 1;
            async move {
                if untyped_revert_calls < 2 {
                    bail!("execution reverted");
                }
                Ok(11)
            }
        })
        .await;
        assert_eq!(untyped_revert_res.unwrap(), 11);
        assert_eq!(untyped_revert_calls, 2);

        let mut untyped_getamounts_calls = 0_usize;
        let untyped_getamounts_res: Result<u64> =
            retry_async(2, "test_untyped_getamountsout", || {
                untyped_getamounts_calls += 1;
                async move {
                    if untyped_getamounts_calls < 2 {
                        bail!("AerodromeV2 getAmountsOut failed");
                    }
                    Ok(22)
                }
            })
            .await;
        assert_eq!(untyped_getamounts_res.unwrap(), 22);
        assert_eq!(untyped_getamounts_calls, 2);

        let mut unknown_calls = 0_usize;
        let unknown_res: Result<u64> = retry_async(2, "test_unknown", || {
            unknown_calls += 1;
            async move {
                if unknown_calls < 2 {
                    bail!("unexpected provider glitch");
                }
                Ok(42)
            }
        })
        .await;
        assert_eq!(unknown_res.unwrap(), 42);
        assert_eq!(unknown_calls, 2);
    }

    #[test]
    fn test_quote_coverage_report_accounting() {
        let weth = Address::from_str(WETH_BASE).unwrap();
        let usdc = Address::from_str(USDC_BASE).unwrap();
        let p_v2 = Address::repeat_byte(0x11);
        let p_v3 = Address::repeat_byte(0x12);

        let initial_pools = vec![
            InitialPoolSnapshot {
                id: PoolId::new(
                    BASE_CHAIN_ID,
                    p_v2,
                    PoolProtocol::UniswapV2,
                    weth,
                    usdc,
                    Some(30),
                    None,
                    None,
                    None,
                )
                .unwrap(),
                state: ProtocolPoolState::UniswapV2 {
                    reserve0: 100_000_000_000_000_000_000,
                    reserve1: 300_000_000_000,
                    block_timestamp_last: 1,
                },
            },
            InitialPoolSnapshot {
                id: PoolId::new(
                    BASE_CHAIN_ID,
                    p_v3,
                    PoolProtocol::UniswapV3,
                    weth,
                    usdc,
                    None,
                    Some(500),
                    None,
                    Some(10),
                )
                .unwrap(),
                state: ProtocolPoolState::UniswapV3 {
                    sqrt_price_x96: U256::from(1_u128 << 96),
                    tick: 0,
                    liquidity: 1_000_000,
                    tick_completeness: TickMapCompleteness::Complete {
                        word_min: 0,
                        word_max: 0,
                        initialized_ticks: 0,
                    },
                    tick_spacing: 10,
                    ticks: BTreeMap::new(),
                },
            },
        ];

        let route = ReplayRouteSpec {
            symbol: "WETH->USDC (UniV2->UniV3(500))".to_string(),
            lender: "BalancerV2".to_string(),
            borrow_token: weth,
            intermediate_token: usdc,
            leg1: VerifiedSwapLeg {
                pool: p_v2,
                protocol: PoolProtocol::UniswapV2,
                router_or_quoter: Address::repeat_byte(0x21),
                factory: Address::repeat_byte(0x31),
                fee_or_tick_spacing: 0,
                stable: false,
            },
            leg2: VerifiedSwapLeg {
                pool: p_v3,
                protocol: PoolProtocol::UniswapV3,
                router_or_quoter: Address::repeat_byte(0x22),
                factory: Address::repeat_byte(0x32),
                fee_or_tick_spacing: 500,
                stable: false,
            },
        };
        let route_loans = vec![(route, vec![10_000_000_000_000_000_u128])];
        let ds = HistoricalReplayDataset {
            chain_id: BASE_CHAIN_ID,
            baseline_block: 100,
            baseline_block_hash: B256::repeat_byte(0xaa),
            initial_pools,
            blocks: vec![RecordedBlockData {
                block_number: 101,
                block_hash: B256::repeat_byte(0x01),
                parent_hash: B256::repeat_byte(0xaa),
                base_fee_per_gas_wei: Some(1_000_000),
                estimated_l1_fee_wei: Some(500_000),
                estimated_l1_fee_source: Some(CostSource::EstimatedGasPriceOracleCalldataOnly),
                financing: BlockFinancingEvidence {
                    lender: "BalancerV2".to_string(),
                    block_number: 101,
                    block_hash: B256::repeat_byte(0x01),
                    source_contract: Address::ZERO,
                    fee_evidence: FinancingFeeEvidence::VerifiedOnChain {
                        fee_bps: 0,
                        source: "test".to_string(),
                    },
                },
                events: vec![],
                recorded_quotes: vec![], // leg2 V3 quote missing -> failed_quotes=1
            }],
        };
        let mut missing_blocks = BTreeMap::new();
        missing_blocks.insert(102, "missing".to_string()); // adds 2 missing quotes

        let cov = compute_quote_coverage_report(&ds, &route_loans, &missing_blocks).unwrap();
        assert_eq!(cov.expected_quote_evaluations, 4);
        assert_eq!(cov.attempted_quote_evaluations, 2);
        assert_eq!(cov.successful_exact_block_rpc_quotes, 0);
        assert_eq!(cov.successful_local_state_quotes, 1);
        assert_eq!(cov.failed_quotes, 1);
        assert_eq!(cov.missing_quotes, 2);
        assert_eq!(cov.skipped_dependency_quotes, 0);
        assert_eq!(cov.quote_attempt_success_rate.denominator, 2);
        assert_eq!(cov.quote_attempt_success_rate.missing_data_count, 1);
        assert_eq!(cov.quote_attempt_success_rate.rate_bps, Some(5000));
        assert_eq!(cov.total_route_leg_completion_rate.denominator, 4);
        assert_eq!(cov.total_route_leg_completion_rate.missing_data_count, 3);
        assert_eq!(cov.total_route_leg_completion_rate.rate_bps, Some(2500));
        assert_eq!(cov.rpc_only_coverage_rate.numerator, 0);
        assert_eq!(cov.rpc_only_coverage_rate.rate_bps, Some(0));
        assert!(cov.by_protocol.contains_key("UniswapV2"));
        assert!(cov.by_protocol.contains_key("UniswapV3"));
        assert!(cov.by_borrow_direction.contains_key("WETH->USDC"));
        assert!(cov.by_loan_size.contains_key("WETH:10000000000000000"));

        // Now verify SkippedDependency when leg1 fails (e.g. V3 leg1 fails -> V2 leg2 is SkippedDependency)
        let route_v3_first = ReplayRouteSpec {
            symbol: "WETH->USDC (UniV3(500)->UniV2)".to_string(),
            lender: "BalancerV2".to_string(),
            borrow_token: weth,
            intermediate_token: usdc,
            leg1: VerifiedSwapLeg {
                pool: p_v3,
                protocol: PoolProtocol::UniswapV3,
                router_or_quoter: Address::repeat_byte(0x22),
                factory: Address::repeat_byte(0x32),
                fee_or_tick_spacing: 500,
                stable: false,
            },
            leg2: VerifiedSwapLeg {
                pool: p_v2,
                protocol: PoolProtocol::UniswapV2,
                router_or_quoter: Address::repeat_byte(0x21),
                factory: Address::repeat_byte(0x31),
                fee_or_tick_spacing: 0,
                stable: false,
            },
        };
        let cov_skip = compute_quote_coverage_report(
            &ds,
            &[(route_v3_first, vec![10_000_000_000_000_000_u128])],
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(cov_skip.expected_quote_evaluations, 2);
        assert_eq!(cov_skip.attempted_quote_evaluations, 1);
        assert_eq!(cov_skip.failed_quotes, 1);
        assert_eq!(cov_skip.missing_quotes, 0);
        assert_eq!(cov_skip.skipped_dependency_quotes, 1);
        assert_eq!(cov_skip.quote_attempt_success_rate.denominator, 1);
        assert_eq!(cov_skip.quote_attempt_success_rate.rate_bps, Some(0));
    }

    #[test]
    fn test_canonical_log_ordering_rejects_missing_indices() {
        let mut valid_log = alloy::rpc::types::Log::default();
        valid_log.block_number = Some(100);
        valid_log.transaction_index = Some(2);
        valid_log.log_index = Some(5);
        assert_eq!(extract_log_order_key(&valid_log).unwrap(), (100, 2, 5));

        let mut missing_tx_idx = valid_log.clone();
        missing_tx_idx.transaction_index = None;
        assert!(extract_log_order_key(&missing_tx_idx).is_err());

        let mut missing_log_idx = valid_log.clone();
        missing_log_idx.log_index = None;
        assert!(extract_log_order_key(&missing_log_idx).is_err());

        let mut batch = vec![valid_log.clone(), missing_tx_idx];
        assert!(sort_logs_canonical(&mut batch).is_err());

        let mut dup_batch = vec![valid_log.clone(), valid_log];
        assert!(sort_logs_canonical(&mut dup_batch).is_err());
    }

    #[test]
    fn test_evaluate_rpc_candidate_parity_distinguishes_exact_mismatch_and_failures() {
        let p1 = Address::repeat_byte(0x11);
        let p2 = Address::repeat_byte(0x22);

        let exact_pos = evaluate_rpc_candidate_parity(
            100,
            B256::ZERO,
            "WETH",
            p1,
            p2,
            1_000,
            2_000,
            1_050,
            Ok(2_000),
            Some(Ok(1_050)),
        );
        assert_eq!(exact_pos.status, "EXACT_MATCH_POSITIVE_GROSS");
        assert!(
            exact_pos.leg1_exact_match
                && exact_pos.leg2_exact_match
                && exact_pos.rpc_positive_gross
        );

        let mismatch_pos = evaluate_rpc_candidate_parity(
            100,
            B256::ZERO,
            "USDC",
            p1,
            p2,
            1_000,
            2_000,
            1_050,
            Ok(1_999),
            Some(Ok(1_040)),
        );
        assert_eq!(mismatch_pos.status, "QUOTE_MISMATCH");
        assert!(!mismatch_pos.leg1_exact_match);
        assert!(mismatch_pos.rpc_positive_gross);

        let skipped = evaluate_rpc_candidate_parity(
            100,
            B256::ZERO,
            "WETH",
            p1,
            p2,
            1_000,
            2_000,
            1_050,
            Err("revert".to_string()),
            None,
        );
        assert_eq!(skipped.status, "LEG1_RPC_FAILED_SKIPPED_DEPENDENCY");
        assert!(!skipped.rpc_positive_gross);
    }

    #[test]
    fn test_dynamic_fee_target_rejects_missing_aero_v2_stable_flag() {
        let entry = DiscoveredPoolEntry {
            label: "AeroV2_missing_stable".to_string(),
            pool_id: PoolId {
                chain_id: 8453,
                address: Address::repeat_byte(0xaa),
                protocol: PoolProtocol::AerodromeV2,
                token0: Address::repeat_byte(0x01),
                token1: Address::repeat_byte(0x02),
                fee_bps: None,
                fee_tier: None,
                stable: None,
                tick_spacing: None,
            },
            leg: VerifiedSwapLeg {
                pool: Address::repeat_byte(0xaa),
                protocol: PoolProtocol::AerodromeV2,
                router_or_quoter: Address::repeat_byte(0xbb),
                factory: Address::repeat_byte(0xcc),
                fee_or_tick_spacing: 0,
                stable: false,
            },
        };
        assert!(build_dynamic_fee_target(&entry).is_err());
    }

    #[test]
    fn test_parse_fee_hex_response_and_coverage_gate() {
        assert_eq!(parse_fee_hex_response("0x0092").unwrap(), 146);
        assert!(parse_fee_hex_response("").is_err());
        assert!(parse_fee_hex_response("0x").is_err());
        assert!(parse_fee_hex_response("146").is_err());
        assert!(parse_fee_hex_response("0xzzzz").is_err());
        assert!(parse_fee_hex_response("0x100000000").is_err());

        assert_eq!(compute_fee_coverage_bps(3465, 3500), (9900, true));
        assert_eq!(compute_fee_coverage_bps(3464, 3500), (9897, false));
        assert_eq!(compute_fee_coverage_bps(1187, 3500), (3391, false));
    }

    #[test]
    fn test_select_stratified_candidates_covers_terciles_and_directions() {
        let p1 = Address::repeat_byte(0x01);
        let p2 = Address::repeat_byte(0x02);
        let p3 = Address::repeat_byte(0x03);
        let p4 = Address::repeat_byte(0x04);
        let pool = vec![
            ("early", "WETH", p1, p2, 100, 10, 1u32),
            ("early", "USDC", p2, p1, 100, 12, 2u32),
            ("middle", "WETH", p3, p4, 100, 2, 3u32),
            ("late", "USDC", p4, p3, 100, 1, 4u32),
        ];
        let picked = select_stratified_candidates(&pool, 4);
        assert_eq!(picked, vec![1, 2, 3, 4]);
    }

    #[test]
    fn test_enforced_coverage_gate_and_status_classification() {
        let valid = HistoricalEvaluationGateInput {
            header_continuity_ok: true,
            state_reconstruction_ok: true,
            blocks_reconstructed: 500,
            expected_blocks: 500,
            fee_complete: true,
            state_checks_total: EXPECTED_STAGE_A_STATE_CHECKS,
            expected_state_checks: EXPECTED_STAGE_A_STATE_CHECKS,
            state_mismatches: 0,
            predetermined_parity_checked: EXPECTED_PREDETERMINED_PARITY_CHECKS,
            expected_predetermined_parity_checks: EXPECTED_PREDETERMINED_PARITY_CHECKS,
            parity_mismatches: 0,
            parity_rpc_failures: 0,
            parity_skipped_dependency: 0,
        };

        // 98.9% (3461/3500 = 9888 bps) fails the 99% gate and is BLOCKED
        let (bps, ok) = compute_fee_coverage_bps(3461, 3500);
        assert_eq!(bps, 9888);
        assert!(!ok);
        assert_eq!(
            compute_historical_evaluation_status(HistoricalEvaluationGateInput {
                fee_complete: ok,
                ..valid
            }),
            "BLOCKED_INCOMPLETE_FEE_COVERAGE"
        );
        // Incomplete reconstruction / header continuity / block count must block
        assert_eq!(
            compute_historical_evaluation_status(HistoricalEvaluationGateInput {
                header_continuity_ok: false,
                ..valid
            }),
            "BLOCKED_INCOMPLETE_RECONSTRUCTION"
        );
        assert_eq!(
            compute_historical_evaluation_status(HistoricalEvaluationGateInput {
                state_reconstruction_ok: false,
                ..valid
            }),
            "BLOCKED_INCOMPLETE_RECONSTRUCTION"
        );
        assert_eq!(
            compute_historical_evaluation_status(HistoricalEvaluationGateInput {
                blocks_reconstructed: 499,
                ..valid
            }),
            "BLOCKED_INCOMPLETE_RECONSTRUCTION"
        );
        // Empty parity sample must report NOT_VALIDATED, not zero mismatches
        assert_eq!(
            compute_historical_evaluation_status(HistoricalEvaluationGateInput {
                predetermined_parity_checked: 0,
                ..valid
            }),
            "NOT_VALIDATED_EMPTY_PARITY_SAMPLE"
        );
        // Partial parity (1/24) or partial state checks (15/16) cannot be VALIDATED_COMPLETE
        assert_eq!(
            compute_historical_evaluation_status(HistoricalEvaluationGateInput {
                predetermined_parity_checked: 1,
                ..valid
            }),
            "NOT_VALIDATED_INCOMPLETE_VALIDATION_SAMPLE"
        );
        assert_eq!(
            compute_historical_evaluation_status(HistoricalEvaluationGateInput {
                state_checks_total: 15,
                ..valid
            }),
            "NOT_VALIDATED_INCOMPLETE_VALIDATION_SAMPLE"
        );
        // Any state/parity mismatch, RPC failure, or skipped dependency fails
        assert_eq!(
            compute_historical_evaluation_status(HistoricalEvaluationGateInput {
                state_mismatches: 1,
                ..valid
            }),
            "FAILED_PARITY_OR_STATE_MISMATCH"
        );
        assert_eq!(
            compute_historical_evaluation_status(HistoricalEvaluationGateInput {
                parity_mismatches: 1,
                ..valid
            }),
            "FAILED_PARITY_OR_STATE_MISMATCH"
        );
        assert_eq!(
            compute_historical_evaluation_status(HistoricalEvaluationGateInput {
                parity_rpc_failures: 1,
                ..valid
            }),
            "FAILED_PARITY_OR_STATE_MISMATCH"
        );
        assert_eq!(
            compute_historical_evaluation_status(HistoricalEvaluationGateInput {
                parity_skipped_dependency: 1,
                ..valid
            }),
            "FAILED_PARITY_OR_STATE_MISMATCH"
        );
        // Full contract satisfied -> VALIDATED_COMPLETE
        assert_eq!(
            compute_historical_evaluation_status(valid),
            "VALIDATED_COMPLETE"
        );
    }

    #[tokio::test]
    async fn test_adaptive_fee_retry_recovers_batch_partial_malformed_timeout_and_short_response() {
        let jobs = vec![1u32, 2, 3, 4, 5];
        let mut call_num = 0usize;
        let (ok, pending, breakdown) =
            run_adaptive_fee_retry_rounds(jobs, &[5, 2, 1], 0, 0, &[0, 0, 0], |bs, chunk_owned| {
                call_num += 1;
                async move {
                    if bs == 5 {
                        // Round 1: whole batch fails once
                        FeeBatchFetchOutcome::BatchError
                    } else if bs == 2 && chunk_owned == [1, 2] {
                        // Round 2a: partial failure (malformed + rpc error)
                        FeeBatchFetchOutcome::Responses(vec![
                            FeeItemFetchOutcome::Ok("0xzzzz".to_string()),
                            FeeItemFetchOutcome::RpcError,
                        ])
                    } else if bs == 2 && chunk_owned == [3, 4] {
                        // Round 2b: incomplete response cardinality (only 1 of 2 returned)
                        FeeBatchFetchOutcome::Responses(vec![FeeItemFetchOutcome::Ok(
                            "0x73".to_string(),
                        )])
                    } else if bs == 2 && chunk_owned == [5] {
                        // Round 2c: timeout
                        FeeBatchFetchOutcome::Responses(vec![FeeItemFetchOutcome::Timeout])
                    } else {
                        // Round 3 (batch_size=1): all remaining recover
                        FeeBatchFetchOutcome::Responses(vec![FeeItemFetchOutcome::Ok(
                            "0x92".to_string(),
                        )])
                    }
                }
            })
            .await;

        assert!(call_num >= 6);
        assert!(pending.is_empty());
        assert_eq!(ok.len(), 5);
        assert_eq!(breakdown.batch_level_failures, 1);
        assert_eq!(breakdown.malformed_return_data, 1);
        // 1 explicit RpcError (job 2) + 1 missing item from short response (job 4)
        assert_eq!(breakdown.individual_rpc_errors, 2);
        assert_eq!(breakdown.timeouts, 1);
    }

    #[tokio::test]
    async fn test_adaptive_fee_retry_rejects_overlong_batch_response_and_recovers() {
        let jobs = vec![10u32, 20];
        let mut call_num = 0usize;
        let (ok, pending, breakdown) =
            run_adaptive_fee_retry_rounds(jobs, &[2, 1], 0, 0, &[0, 0], |bs, _chunk| {
                call_num += 1;
                async move {
                    if bs == 2 {
                        // Overlong response: 3 entries returned for a 2-item request.
                        FeeBatchFetchOutcome::Responses(vec![
                            FeeItemFetchOutcome::Ok("0x73".to_string()),
                            FeeItemFetchOutcome::Ok("0x73".to_string()),
                            FeeItemFetchOutcome::Ok("0x92".to_string()),
                        ])
                    } else {
                        FeeBatchFetchOutcome::Responses(vec![FeeItemFetchOutcome::Ok(
                            "0x92".to_string(),
                        )])
                    }
                }
            })
            .await;

        assert_eq!(call_num, 3);
        assert!(pending.is_empty());
        assert_eq!(ok, vec![(10, 0x92), (20, 0x92)]);
        assert_eq!(breakdown.batch_level_failures, 1);
        assert_eq!(breakdown.individual_rpc_errors, 0);
        assert_eq!(breakdown.malformed_return_data, 0);
        assert_eq!(breakdown.timeouts, 0);
    }

    #[test]
    fn test_candidate_parity_both_sides_of_loan_boundary() {
        let p1 = Address::repeat_byte(0x11);
        let p2 = Address::repeat_byte(0x22);
        let loan = 10_000_000_000_000_000u128;

        // Just above loan boundary
        let above = evaluate_rpc_candidate_parity(
            100,
            B256::ZERO,
            "WETH",
            p1,
            p2,
            loan,
            15_000_000,
            loan + 1,
            Ok(15_000_000),
            Some(Ok(loan + 1)),
        );
        assert_eq!(above.status, "EXACT_MATCH_POSITIVE_GROSS");
        assert!(above.rpc_positive_gross);

        // Just below loan boundary
        let below = evaluate_rpc_candidate_parity(
            100,
            B256::ZERO,
            "WETH",
            p1,
            p2,
            loan,
            15_000_000,
            loan - 1,
            Ok(15_000_000),
            Some(Ok(loan - 1)),
        );
        assert_eq!(below.status, "EXACT_MATCH_NOT_POSITIVE_GROSS");
        assert!(!below.rpc_positive_gross);
    }

    #[test]
    fn test_candidate_economics_accounting_weth_usdc_and_fail_closed() {
        // WETH profitable after costs (gross = 10_000_000_000_000 wei, flash = 0, L2 = 300k * 2e6 = 6e11, L1 = 1e11)
        let (rows, verdict) = evaluate_candidate_cost_scenario(
            "WETH",
            10_000_000_000_000_000,
            Some(10_010_000_000_000_000),
            Some(1_000_000),
            Some(U256::ZERO),
            Some(100_000_000_000),
            None,
            false,
        );
        assert_eq!(verdict, "POSITIVE_NET_SCENARIO");
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].l2_execution_fee_eth_wei, 600_000_000_000);
        assert_eq!(rows[1].pre_tax_net_borrow_unit, 9_300_000_000_000);
        assert!(rows[1].tax_borrow_unit > 0);
        assert!(rows[1].post_tax_net_borrow_unit < rows[1].pre_tax_net_borrow_unit);

        // WETH negative net when L1 fee exceeds gross spread
        let (neg_rows, neg_verdict) = evaluate_candidate_cost_scenario(
            "WETH",
            10_000_000_000_000_000,
            Some(10_000_000_001_000_000),
            Some(1_000_000),
            Some(U256::ZERO),
            Some(500_000_000_000),
            None,
            false,
        );
        assert_eq!(neg_verdict, "NEGATIVE_NET_AFTER_COSTS");
        assert!(neg_rows[1].pre_tax_net_borrow_unit < 0);
        assert_eq!(neg_rows[1].tax_borrow_unit, 0);

        // USDC borrow without reference rate fails closed
        let (missing_rows, missing_verdict) = evaluate_candidate_cost_scenario(
            "USDC",
            100_000_000,
            Some(100_010_000),
            Some(1_000_000),
            Some(U256::ZERO),
            Some(100_000_000_000),
            None,
            false,
        );
        assert!(missing_rows.is_empty());
        assert_eq!(missing_verdict, "INCOMPLETE_COST_EVIDENCE");

        // Next block spread closed
        let (closed_rows, closed_verdict) = evaluate_candidate_cost_scenario(
            "WETH",
            10_000_000_000_000_000,
            Some(9_999_000_000_000_000),
            Some(1_000_000),
            Some(U256::ZERO),
            Some(100_000_000_000),
            None,
            true,
        );
        assert!(closed_rows.is_empty());
        assert_eq!(closed_verdict, "SPREAD_CLOSED_NEXT_BLOCK");
    }
}
