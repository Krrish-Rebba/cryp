use alloy::eips::BlockId;
use alloy::primitives::{Address, B256, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::sol;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use shared::opportunity_verifier::{compute_post_tax_net_wei, quote_leg_at_block, VerifiedSwapLeg};
use shared::pool_state::PoolProtocol;
use shared::tx_cost::{IGasPriceOracleCost, BASE_GAS_PRICE_ORACLE_ADDRESS};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::str::FromStr;

const BASE_CHAIN_ID: u64 = 8453;
const DEFAULT_RPC_URL: &str = "https://base-mainnet.public.blastapi.io";
const BALANCER_V2_VAULT: &str = "0xBA12222222228d8Ba445958a75a0704d566BF2C8";

// Calibrated median gas from Phase 0.8.0.2.4.1 isolated Anvil fork runs of FlashArbExecutor.sol.
const CALIBRATED_MEDIAN_GAS_UNITS: u64 = 396_040;
const CALIBRATED_SIGNED_TX_L1_FALLBACK_WEI: u128 = 1_219_030_195;

// Canonical Base Mainnet DEX factories / routers / quoters.
const UNI_V2_FACTORY: &str = "0x8909Dc15e40173Ff4699343b6eB8132c65e18eC6";
const UNI_V2_ROUTER: &str = "0x4752ba5DBc23f44D87826276BF6Fd6b1C372aD24";
const UNI_V3_FACTORY: &str = "0x33128a8fc17869897dce68ed026d694621f6fdfd";
const UNI_V3_QUOTER_V2: &str = "0x3d4e44Eb1374240CE5F1B871ab261CD16335B76a";
const AERO_V2_FACTORY: &str = "0x420DD381b31aEf6683db6B902084cB0FFECe40Da";
const AERO_V2_ROUTER: &str = "0xcF77a3Ba9A5CA399B7c97c74d54e5b1Beb874E43";
const AERO_CL_FACTORY: &str = "0x5e7bb104d84c7cb9b682aac2f3d509f5f406809a";
const AERO_CL_QUOTER: &str = "0x254cF9E1E6e233aa1AC962CB9B05b2cfeAaE15b0";

// Canonical Base Mainnet blue-chip token universe (addresses verified on-chain via decimals/symbol).
const BASE_TOKENS: &[(&str, &str)] = &[
    ("WETH", "0x4200000000000000000000000000000000000006"),
    ("USDC", "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913"),
    ("cbBTC", "0xcbB7C0000aB88B473b1f5aFd9ef808440eed33Bf"),
    ("cbETH", "0x2Ae3F1Ec7F1F5012CFEab0185bfc7aa3cf0DEc22"),
    ("wstETH", "0xc1CBa3fCea344f92D9239c08C0568f6F2F0ee452"),
    ("AERO", "0x940181a94A35A4569E4529A3CDfB74e38FD98631"),
    ("DAI", "0x50c5725949A6F0c72E6C4a641F24049A917DB0Cb"),
    ("USDbC", "0xd9aAEc86B65D86f6A7B5B1b0c42FFA531710b6CA"),
];

// High-liquidity Base pairs to discover across all 4 protocol families.
const TARGET_PAIRS: &[(&str, &str)] = &[
    ("WETH", "USDC"), // Phase 0.8.0.2.2 baseline pair (12 pools previously)
    ("WETH", "cbBTC"),
    ("WETH", "cbETH"),
    ("WETH", "wstETH"),
    ("WETH", "AERO"),
    ("WETH", "DAI"),
    ("WETH", "USDbC"),
    ("USDC", "cbBTC"),
    ("USDC", "DAI"),
    ("USDC", "USDbC"),
    ("USDC", "AERO"),
];

const UNI_V3_FEE_TIERS: &[u32] = &[100, 500, 3000, 10000];
const AERO_CL_TICK_SPACINGS: &[i32] = &[1, 50, 100, 200, 2000];

const WETH_PREVIOUS_BASELINE_COUNT: usize = 12;
const WETH_PREVIOUS_ROUTE_COUNT: usize = 132;

sol! {
    #[sol(rpc)]
    interface IERC20Meta {
        function decimals() external view returns (uint8);
        function symbol() external view returns (string);
        function balanceOf(address account) external view returns (uint256);
    }

    #[sol(rpc)]
    interface IUniV2Factory {
        function getPair(address tokenA, address tokenB) external view returns (address pair);
    }

    #[sol(rpc)]
    interface IUniV2Pair {
        function factory() external view returns (address);
        function token0() external view returns (address);
        function token1() external view returns (address);
        function getReserves() external view returns (uint112 reserve0, uint112 reserve1, uint32 blockTimestampLast);
    }

    #[sol(rpc)]
    interface IUniV3Factory {
        function getPool(address tokenA, address tokenB, uint24 fee) external view returns (address pool);
    }

    #[sol(rpc)]
    interface IUniV3Pool {
        function factory() external view returns (address);
        function token0() external view returns (address);
        function token1() external view returns (address);
        function fee() external view returns (uint24);
        function liquidity() external view returns (uint128);
    }

    #[sol(rpc)]
    interface IAeroV2Factory {
        function getPool(address tokenA, address tokenB, bool stable) external view returns (address);
        function getFee(address pool, bool stable) external view returns (uint256);
    }

    #[sol(rpc)]
    interface IAeroV2Pool {
        function factory() external view returns (address);
        function token0() external view returns (address);
        function token1() external view returns (address);
        function stable() external view returns (bool);
        function getReserves() external view returns (uint256 reserve0, uint256 reserve1, uint256 blockTimestampLast);
    }

    #[sol(rpc)]
    interface IAeroCLFactory {
        function getPool(address tokenA, address tokenB, int24 tickSpacing) external view returns (address);
    }

    #[sol(rpc)]
    interface IAeroCLPool {
        function factory() external view returns (address);
        function token0() external view returns (address);
        function token1() external view returns (address);
        function fee() external view returns (uint24);
        function liquidity() external view returns (uint128);
    }

    #[sol(rpc)]
    interface IBalancerVaultBal {
        function getProtocolFeesCollector() external view returns (address);
    }

    #[sol(rpc)]
    interface IProtocolFeesCollectorBal {
        function getFlashLoanFeePercentage() external view returns (uint256);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TokenInfo {
    symbol: String,
    address: String,
    decimals: u8,
    balancer_vault_balance_raw: String,
    borrowable_from_balancer: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ValidatedPoolRecord {
    pool: String,
    protocol: String,
    pair_label: String,
    token0: String,
    token1: String,
    token0_symbol: String,
    token1_symbol: String,
    token0_decimals: u8,
    token1_decimals: u8,
    factory: String,
    router_or_quoter: String,
    fee_or_tick_spacing: i32,
    effective_fee_bps_or_pips: u32,
    stable: bool,
    liquidity_or_reserve0: String,
    reserve1_if_v2: Option<String>,
    deployment_verified: bool,
    previously_in_weth_usdc_baseline: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ExcludedPoolRecord {
    protocol: String,
    pair_label: String,
    pool: Option<String>,
    tier_desc: String,
    reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct DirectionalRoute {
    borrow_symbol: String,
    inter_symbol: String,
    pair_label: String,
    leg1_pool: String,
    leg1_protocol: String,
    leg2_pool: String,
    leg2_protocol: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CandidateEvaluation {
    block_number: u64,
    block_hash: String,
    borrow_symbol: String,
    inter_symbol: String,
    pair_label: String,
    leg1_pool: String,
    leg1_protocol: String,
    leg2_pool: String,
    leg2_protocol: String,
    loan_amount_raw: String,
    rpc_leg1_out_raw: String,
    rpc_leg2_out_raw: String,
    gross_spread_raw: String,
    estimated_l2_fee_eth_wei: String,
    estimated_l1_fee_eth_wei: String,
    calibrated_gas_units: u64,
    net_positive_at_0_gwei: Option<bool>,
    pre_tax_net_0_gwei_raw: Option<String>,
    post_tax_net_0_gwei_raw: Option<String>,
    independently_verified_rpc: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RegistryDiscoveryStats {
    attempted_factory_lookups: usize,
    zero_address_no_pool: usize,
    rpc_lookup_failures: usize,
    excluded_pools: usize,
    validated_pools: usize,
    discovery_wall_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ExpandedUniverseReport {
    chain_id: u64,
    snapshot_block: u64,
    snapshot_block_hash: String,
    rpc_url_redacted: String,
    previously_validated_pools: usize,
    newly_validated_pools: usize,
    total_validated_pools: usize,
    previously_validated_routes: usize,
    total_validated_routes: usize,
    invalid_or_duplicate_routes_rejected: usize,
    unsupported_protocols_excluded: Vec<String>,
    registry_stats: RegistryDiscoveryStats,
    tokens: Vec<TokenInfo>,
    validated_pools_by_protocol: BTreeMap<String, usize>,
    validated_pools_by_pair: BTreeMap<String, usize>,
    validated_routes_by_pair: BTreeMap<String, usize>,
    eval_blocks_sampled: Vec<u64>,
    eval_routes_checked: usize,
    eval_total_quote_attempts: usize,
    eval_quote_failures: usize,
    eval_wall_ms: u64,
    positive_gross_candidates_count: usize,
    positive_net_candidates_0_gwei_count: usize,
    independently_verified_candidate_count: usize,
    cost_model_assumptions: Vec<String>,
    limitations: Vec<String>,
    validated_pools: Vec<ValidatedPoolRecord>,
    excluded_pools: Vec<ExcludedPoolRecord>,
    positive_gross_candidates: Vec<CandidateEvaluation>,
}

fn generate_validated_routes(
    pools: &[ValidatedPoolRecord],
    borrowable_symbols: &BTreeSet<String>,
) -> (Vec<DirectionalRoute>, usize) {
    let mut seen: BTreeSet<(String, String, String, String)> = BTreeSet::new();
    let mut routes = Vec::new();
    let mut rejected = 0usize;

    for p1 in pools {
        for p2 in pools {
            if p1.pool == p2.pool {
                continue;
            }
            if p1.pair_label != p2.pair_label {
                continue;
            }
            // Both borrow_symbol directions if borrowable on Balancer Vault.
            for (borrow_sym, inter_sym) in [
                (&p1.token0_symbol, &p1.token1_symbol),
                (&p1.token1_symbol, &p1.token0_symbol),
            ] {
                if borrow_sym == inter_sym {
                    rejected += 1;
                    continue;
                }
                if !borrowable_symbols.contains(borrow_sym) {
                    continue;
                }
                let key = (
                    borrow_sym.clone(),
                    inter_sym.clone(),
                    p1.pool.clone(),
                    p2.pool.clone(),
                );
                if !seen.insert(key) {
                    rejected += 1;
                    continue;
                }
                routes.push(DirectionalRoute {
                    borrow_symbol: borrow_sym.clone(),
                    inter_symbol: inter_sym.clone(),
                    pair_label: p1.pair_label.clone(),
                    leg1_pool: p1.pool.clone(),
                    leg1_protocol: p1.protocol.clone(),
                    leg2_pool: p2.pool.clone(),
                    leg2_protocol: p2.protocol.clone(),
                });
            }
        }
    }
    (routes, rejected)
}

fn is_valid_nonzero_liquidity(raw: U256) -> bool {
    !raw.is_zero()
}

fn canonical_pair_label(a: &str, b: &str) -> String {
    if a <= b {
        format!("{a}/{b}")
    } else {
        format!("{b}/{a}")
    }
}

fn default_loan_sizes(symbol: &str, decimals: u8) -> Vec<u128> {
    match symbol {
        "WETH" => vec![10_000_000_000_000_000, 50_000_000_000_000_000], // 0.01, 0.05 WETH
        "USDC" | "USDbC" => vec![25_000_000, 100_000_000],              // 25, 100 USD
        "DAI" => vec![25_000_000_000_000_000_000, 100_000_000_000_000_000_000], // 25, 100 DAI
        "cbBTC" => vec![50_000, 200_000],                               // 0.0005, 0.002 BTC
        _ => {
            let one = 10u128.saturating_pow(decimals as u32);
            vec![one / 10, one]
        }
    }
}

async fn retry_rpc<F, Fut, T>(max_retries: usize, op: &str, mut f: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let mut attempt = 0usize;
    loop {
        match f().await {
            Ok(v) => return Ok(v),
            Err(e) if attempt < max_retries => {
                attempt += 1;
                let backoff = 350u64 * (1u64 << attempt.min(4));
                eprintln!("WARN retry op={op} attempt={attempt} backoff_ms={backoff} err={e}");
                tokio::time::sleep(std::time::Duration::from_millis(backoff)).await;
            }
            Err(e) => return Err(e).with_context(|| format!("{op} failed")),
        }
    }
}

fn redact_url(url: &str) -> String {
    if let Some((scheme, rest)) = url.split_once("://") {
        let host = rest.split('/').next().unwrap_or("");
        format!("{scheme}://{host}")
    } else {
        url.to_string()
    }
}

fn parse_args() -> Result<(String, PathBuf, Option<u64>, usize)> {
    let mut rpc_url = std::env::var("RPC_URL").unwrap_or_else(|_| DEFAULT_RPC_URL.to_string());
    let mut output = PathBuf::from("reports/phase_0_8_0_2_5_expanded_market_universe.json");
    let mut block_opt: Option<u64> = None;
    let mut max_routes_eval: usize = 60;
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--rpc-url" => {
                i += 1;
                rpc_url = args.get(i).context("--rpc-url")?.clone();
            }
            "--output" => {
                i += 1;
                output = PathBuf::from(args.get(i).context("--output")?);
            }
            "--block" => {
                i += 1;
                block_opt = Some(args.get(i).context("--block")?.parse()?);
            }
            "--max-routes-eval" => {
                i += 1;
                max_routes_eval = args.get(i).context("--max-routes-eval")?.parse()?;
            }
            other => anyhow::bail!("Unknown arg: {other}"),
        }
        i += 1;
    }
    Ok((rpc_url, output, block_opt, max_routes_eval))
}

#[tokio::main]
async fn main() -> Result<()> {
    let (rpc_url, output_path, block_opt, max_routes_eval) = parse_args()?;
    let provider = ProviderBuilder::new().on_http(rpc_url.parse()?);
    let max_retries = 6usize;

    let snapshot_block = match block_opt {
        Some(b) => b,
        None => {
            retry_rpc(max_retries, "get_block_number", || async {
                Ok(provider.get_block_number().await?)
            })
            .await?
        }
    };
    let blk = retry_rpc(max_retries, "get_snapshot_block", || async {
        provider
            .get_block_by_number(snapshot_block.into(), false.into())
            .await?
            .with_context(|| format!("block {snapshot_block} missing"))
    })
    .await?;
    let snapshot_hash: B256 = blk.header.hash;
    let bid = BlockId::Hash(snapshot_hash.into());
    let base_fee_wei = blk.header.base_fee_per_gas.map(|v| v as u128).unwrap_or(0);

    let vault_addr = Address::from_str(BALANCER_V2_VAULT)?;
    let uni_v2_fac = IUniV2Factory::new(Address::from_str(UNI_V2_FACTORY)?, &provider);
    let uni_v3_fac = IUniV3Factory::new(Address::from_str(UNI_V3_FACTORY)?, &provider);
    let aero_v2_fac = IAeroV2Factory::new(Address::from_str(AERO_V2_FACTORY)?, &provider);
    let aero_cl_fac = IAeroCLFactory::new(Address::from_str(AERO_CL_FACTORY)?, &provider);
    let oracle =
        IGasPriceOracleCost::new(Address::from_str(BASE_GAS_PRICE_ORACLE_ADDRESS)?, &provider);
    let vault = IBalancerVaultBal::new(vault_addr, &provider);

    // 1. Verify all 8 canonical Base tokens on-chain (decimals, symbol, Balancer Vault balance).
    let mut token_addrs: HashMap<String, Address> = HashMap::new();
    let mut token_decs: HashMap<Address, (String, u8)> = HashMap::new();
    let mut token_records: Vec<TokenInfo> = Vec::new();
    let mut borrowable_symbols: BTreeSet<String> = BTreeSet::new();

    for &(sym, addr_str) in BASE_TOKENS {
        let addr = Address::from_str(addr_str)?;
        let erc = IERC20Meta::new(addr, &provider);
        let dec = retry_rpc(max_retries, "erc20_decimals", || async {
            Ok(erc.decimals().block(bid).call().await?._0)
        })
        .await?;
        let onchain_sym = retry_rpc(max_retries, "erc20_symbol", || async {
            Ok(erc.symbol().block(bid).call().await?._0)
        })
        .await
        .unwrap_or_else(|_| sym.to_string());
        let bal = retry_rpc(max_retries, "balancer_balance", || async {
            Ok(erc.balanceOf(vault_addr).block(bid).call().await?._0)
        })
        .await
        .unwrap_or(U256::ZERO);
        let borrowable =
            !bal.is_zero() && matches!(sym, "WETH" | "USDC" | "cbBTC" | "DAI" | "USDbC");
        if borrowable {
            borrowable_symbols.insert(sym.to_string());
        }
        token_addrs.insert(sym.to_string(), addr);
        token_decs.insert(addr, (sym.to_string(), dec));
        token_records.push(TokenInfo {
            symbol: onchain_sym,
            address: format!("{addr:?}"),
            decimals: dec,
            balancer_vault_balance_raw: bal.to_string(),
            borrowable_from_balancer: borrowable,
        });
    }

    // 2. Discover & strictly verify pools across all 11 pairs x 4 protocols.
    let disc_t0 = std::time::Instant::now();
    let mut attempted_lookups = 0usize;
    let mut zero_no_pool = 0usize;
    let mut lookup_failures = 0usize;
    let mut validated_pools: Vec<ValidatedPoolRecord> = Vec::new();
    let mut excluded_pools: Vec<ExcludedPoolRecord> = Vec::new();
    let mut seen_pool_addrs: BTreeSet<String> = BTreeSet::new();
    let mut verified_legs_by_pool: HashMap<String, VerifiedSwapLeg> = HashMap::new();

    for &(sym_a, sym_b) in TARGET_PAIRS {
        let addr_a = token_addrs[sym_a];
        let addr_b = token_addrs[sym_b];
        let pair_label = canonical_pair_label(sym_a, sym_b);
        let is_baseline_pair = pair_label == "USDC/WETH";

        // 2a. Uniswap V2
        attempted_lookups += 1;
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        match retry_rpc(max_retries, "uni_v2_get_pair", || async {
            Ok(uni_v2_fac
                .getPair(addr_a, addr_b)
                .block(bid)
                .call()
                .await?
                .pair)
        })
        .await
        {
            Ok(pool) if pool == Address::ZERO => zero_no_pool += 1,
            Ok(pool) => {
                let pkey = format!("{pool:?}").to_lowercase();
                if seen_pool_addrs.insert(pkey.clone()) {
                    let pair = IUniV2Pair::new(pool, &provider);
                    let fac_ok = retry_rpc(max_retries, "uni_v2_fac", || async {
                        Ok(pair.factory().block(bid).call().await?._0)
                    })
                    .await
                    .map(|f| f == Address::from_str(UNI_V2_FACTORY).unwrap())
                    .unwrap_or(false);
                    let res = retry_rpc(max_retries, "uni_v2_res", || async {
                        let r = pair.getReserves().block(bid).call().await?;
                        Ok((U256::from(r.reserve0), U256::from(r.reserve1)))
                    })
                    .await;
                    let t0 = retry_rpc(max_retries, "uni_v2_t0", || async {
                        Ok(pair.token0().block(bid).call().await?._0)
                    })
                    .await;
                    let t1 = retry_rpc(max_retries, "uni_v2_t1", || async {
                        Ok(pair.token1().block(bid).call().await?._0)
                    })
                    .await;
                    match (fac_ok, res, t0, t1) {
                        (true, Ok((r0, r1)), Ok(tk0), Ok(tk1))
                            if is_valid_nonzero_liquidity(r0) && is_valid_nonzero_liquidity(r1) =>
                        {
                            if let (Some((s0, d0)), Some((s1, d1))) =
                                (token_decs.get(&tk0), token_decs.get(&tk1))
                            {
                                validated_pools.push(ValidatedPoolRecord {
                                    pool: pkey.clone(),
                                    protocol: "UniswapV2".to_string(),
                                    pair_label: pair_label.clone(),
                                    token0: format!("{tk0:?}").to_lowercase(),
                                    token1: format!("{tk1:?}").to_lowercase(),
                                    token0_symbol: s0.clone(),
                                    token1_symbol: s1.clone(),
                                    token0_decimals: *d0,
                                    token1_decimals: *d1,
                                    factory: UNI_V2_FACTORY.to_lowercase(),
                                    router_or_quoter: UNI_V2_ROUTER.to_lowercase(),
                                    fee_or_tick_spacing: 30,
                                    effective_fee_bps_or_pips: 30,
                                    stable: false,
                                    liquidity_or_reserve0: r0.to_string(),
                                    reserve1_if_v2: Some(r1.to_string()),
                                    deployment_verified: true,
                                    previously_in_weth_usdc_baseline: is_baseline_pair,
                                });
                                verified_legs_by_pool.insert(
                                    pkey,
                                    VerifiedSwapLeg {
                                        pool,
                                        protocol: PoolProtocol::UniswapV2,
                                        router_or_quoter: Address::from_str(UNI_V2_ROUTER)?,
                                        factory: Address::from_str(UNI_V2_FACTORY)?,
                                        fee_or_tick_spacing: 30,
                                        stable: false,
                                    },
                                );
                            }
                        }
                        _ => excluded_pools.push(ExcludedPoolRecord {
                            protocol: "UniswapV2".to_string(),
                            pair_label: pair_label.clone(),
                            pool: Some(pkey),
                            tier_desc: "30bps".to_string(),
                            reason: if !fac_ok {
                                "FACTORY_IDENTITY_MISMATCH"
                            } else {
                                "ZERO_OR_UNAVAILABLE_RESERVES"
                            }
                            .to_string(),
                        }),
                    }
                }
            }
            Err(_) => lookup_failures += 1,
        }

        // 2b. Uniswap V3
        for &fee_tier in UNI_V3_FEE_TIERS {
            attempted_lookups += 1;
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            match retry_rpc(max_retries, "uni_v3_get_pool", || async {
                Ok(uni_v3_fac
                    .getPool(addr_a, addr_b, fee_tier.try_into().unwrap())
                    .block(bid)
                    .call()
                    .await?
                    .pool)
            })
            .await
            {
                Ok(pool) if pool == Address::ZERO => zero_no_pool += 1,
                Ok(pool) => {
                    let pkey = format!("{pool:?}").to_lowercase();
                    if seen_pool_addrs.insert(pkey.clone()) {
                        let pc = IUniV3Pool::new(pool, &provider);
                        let fac_ok = retry_rpc(max_retries, "uni_v3_fac", || async {
                            Ok(pc.factory().block(bid).call().await?._0)
                        })
                        .await
                        .map(|f| f == Address::from_str(UNI_V3_FACTORY).unwrap())
                        .unwrap_or(false);
                        let liq = retry_rpc(max_retries, "uni_v3_liq", || async {
                            Ok(U256::from(pc.liquidity().block(bid).call().await?._0))
                        })
                        .await;
                        let fee_onchain = retry_rpc(max_retries, "uni_v3_fee", || async {
                            Ok(pc.fee().block(bid).call().await?._0.to::<u32>())
                        })
                        .await;
                        let t0 = retry_rpc(max_retries, "uni_v3_t0", || async {
                            Ok(pc.token0().block(bid).call().await?._0)
                        })
                        .await;
                        let t1 = retry_rpc(max_retries, "uni_v3_t1", || async {
                            Ok(pc.token1().block(bid).call().await?._0)
                        })
                        .await;
                        match (fac_ok, liq, fee_onchain, t0, t1) {
                            (true, Ok(l), Ok(f), Ok(tk0), Ok(tk1))
                                if is_valid_nonzero_liquidity(l) =>
                            {
                                if let (Some((s0, d0)), Some((s1, d1))) =
                                    (token_decs.get(&tk0), token_decs.get(&tk1))
                                {
                                    validated_pools.push(ValidatedPoolRecord {
                                        pool: pkey.clone(),
                                        protocol: "UniswapV3".to_string(),
                                        pair_label: pair_label.clone(),
                                        token0: format!("{tk0:?}").to_lowercase(),
                                        token1: format!("{tk1:?}").to_lowercase(),
                                        token0_symbol: s0.clone(),
                                        token1_symbol: s1.clone(),
                                        token0_decimals: *d0,
                                        token1_decimals: *d1,
                                        factory: UNI_V3_FACTORY.to_lowercase(),
                                        router_or_quoter: UNI_V3_QUOTER_V2.to_lowercase(),
                                        fee_or_tick_spacing: f as i32,
                                        effective_fee_bps_or_pips: f,
                                        stable: false,
                                        liquidity_or_reserve0: l.to_string(),
                                        reserve1_if_v2: None,
                                        deployment_verified: true,
                                        previously_in_weth_usdc_baseline: is_baseline_pair,
                                    });
                                    verified_legs_by_pool.insert(
                                        pkey,
                                        VerifiedSwapLeg {
                                            pool,
                                            protocol: PoolProtocol::UniswapV3,
                                            router_or_quoter: Address::from_str(UNI_V3_QUOTER_V2)?,
                                            factory: Address::from_str(UNI_V3_FACTORY)?,
                                            fee_or_tick_spacing: f as i32,
                                            stable: false,
                                        },
                                    );
                                }
                            }
                            _ => excluded_pools.push(ExcludedPoolRecord {
                                protocol: "UniswapV3".to_string(),
                                pair_label: pair_label.clone(),
                                pool: Some(pkey),
                                tier_desc: format!("fee={fee_tier}"),
                                reason: if !fac_ok {
                                    "FACTORY_IDENTITY_MISMATCH"
                                } else {
                                    "ZERO_OR_UNAVAILABLE_LIQUIDITY"
                                }
                                .to_string(),
                            }),
                        }
                    }
                }
                Err(_) => lookup_failures += 1,
            }
        }

        // 2c. Aerodrome V2
        for &stable in &[false, true] {
            attempted_lookups += 1;
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            match retry_rpc(max_retries, "aero_v2_get_pool", || async {
                Ok(aero_v2_fac
                    .getPool(addr_a, addr_b, stable)
                    .block(bid)
                    .call()
                    .await?
                    ._0)
            })
            .await
            {
                Ok(pool) if pool == Address::ZERO => zero_no_pool += 1,
                Ok(pool) => {
                    let pkey = format!("{pool:?}").to_lowercase();
                    if seen_pool_addrs.insert(pkey.clone()) {
                        let pc = IAeroV2Pool::new(pool, &provider);
                        let fac_ok = retry_rpc(max_retries, "aero_v2_fac", || async {
                            Ok(pc.factory().block(bid).call().await?._0)
                        })
                        .await
                        .map(|f| f == Address::from_str(AERO_V2_FACTORY).unwrap())
                        .unwrap_or(false);
                        let res = retry_rpc(max_retries, "aero_v2_res", || async {
                            let r = pc.getReserves().block(bid).call().await?;
                            Ok((r.reserve0, r.reserve1))
                        })
                        .await;
                        let fee_bps = retry_rpc(max_retries, "aero_v2_fee", || async {
                            Ok(aero_v2_fac
                                .getFee(pool, stable)
                                .block(bid)
                                .call()
                                .await?
                                ._0
                                .try_into()
                                .unwrap_or(0u32))
                        })
                        .await;
                        let t0 = retry_rpc(max_retries, "aero_v2_t0", || async {
                            Ok(pc.token0().block(bid).call().await?._0)
                        })
                        .await;
                        let t1 = retry_rpc(max_retries, "aero_v2_t1", || async {
                            Ok(pc.token1().block(bid).call().await?._0)
                        })
                        .await;
                        match (fac_ok, res, fee_bps, t0, t1) {
                            (true, Ok((r0, r1)), Ok(fb), Ok(tk0), Ok(tk1))
                                if is_valid_nonzero_liquidity(r0)
                                    && is_valid_nonzero_liquidity(r1)
                                    && fb > 0 =>
                            {
                                if let (Some((s0, d0)), Some((s1, d1))) =
                                    (token_decs.get(&tk0), token_decs.get(&tk1))
                                {
                                    validated_pools.push(ValidatedPoolRecord {
                                        pool: pkey.clone(),
                                        protocol: "AerodromeV2".to_string(),
                                        pair_label: pair_label.clone(),
                                        token0: format!("{tk0:?}").to_lowercase(),
                                        token1: format!("{tk1:?}").to_lowercase(),
                                        token0_symbol: s0.clone(),
                                        token1_symbol: s1.clone(),
                                        token0_decimals: *d0,
                                        token1_decimals: *d1,
                                        factory: AERO_V2_FACTORY.to_lowercase(),
                                        router_or_quoter: AERO_V2_ROUTER.to_lowercase(),
                                        fee_or_tick_spacing: fb as i32,
                                        effective_fee_bps_or_pips: fb,
                                        stable,
                                        liquidity_or_reserve0: r0.to_string(),
                                        reserve1_if_v2: Some(r1.to_string()),
                                        deployment_verified: true,
                                        previously_in_weth_usdc_baseline: is_baseline_pair,
                                    });
                                    verified_legs_by_pool.insert(
                                        pkey,
                                        VerifiedSwapLeg {
                                            pool,
                                            protocol: PoolProtocol::AerodromeV2,
                                            router_or_quoter: Address::from_str(AERO_V2_ROUTER)?,
                                            factory: Address::from_str(AERO_V2_FACTORY)?,
                                            fee_or_tick_spacing: fb as i32,
                                            stable,
                                        },
                                    );
                                }
                            }
                            _ => excluded_pools.push(ExcludedPoolRecord {
                                protocol: "AerodromeV2".to_string(),
                                pair_label: pair_label.clone(),
                                pool: Some(pkey),
                                tier_desc: format!("stable={stable}"),
                                reason: if !fac_ok {
                                    "FACTORY_IDENTITY_MISMATCH"
                                } else {
                                    "ZERO_OR_UNAVAILABLE_RESERVES_OR_FEE"
                                }
                                .to_string(),
                            }),
                        }
                    }
                }
                Err(_) => lookup_failures += 1,
            }
        }

        // 2d. Aerodrome Slipstream CL
        for &ts in AERO_CL_TICK_SPACINGS {
            attempted_lookups += 1;
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            match retry_rpc(max_retries, "aero_cl_get_pool", || async {
                Ok(aero_cl_fac
                    .getPool(addr_a, addr_b, ts.try_into().unwrap())
                    .block(bid)
                    .call()
                    .await?
                    ._0)
            })
            .await
            {
                Ok(pool) if pool == Address::ZERO => zero_no_pool += 1,
                Ok(pool) => {
                    let pkey = format!("{pool:?}").to_lowercase();
                    if seen_pool_addrs.insert(pkey.clone()) {
                        let pc = IAeroCLPool::new(pool, &provider);
                        let fac_ok = retry_rpc(max_retries, "aero_cl_fac", || async {
                            Ok(pc.factory().block(bid).call().await?._0)
                        })
                        .await
                        .map(|f| f == Address::from_str(AERO_CL_FACTORY).unwrap())
                        .unwrap_or(false);
                        let liq = retry_rpc(max_retries, "aero_cl_liq", || async {
                            Ok(U256::from(pc.liquidity().block(bid).call().await?._0))
                        })
                        .await;
                        let fee_pips = retry_rpc(max_retries, "aero_cl_fee", || async {
                            Ok(pc.fee().block(bid).call().await?._0.to::<u32>())
                        })
                        .await;
                        let t0 = retry_rpc(max_retries, "aero_cl_t0", || async {
                            Ok(pc.token0().block(bid).call().await?._0)
                        })
                        .await;
                        let t1 = retry_rpc(max_retries, "aero_cl_t1", || async {
                            Ok(pc.token1().block(bid).call().await?._0)
                        })
                        .await;
                        match (fac_ok, liq, fee_pips, t0, t1) {
                            (true, Ok(l), Ok(fp), Ok(tk0), Ok(tk1))
                                if is_valid_nonzero_liquidity(l) && fp > 0 =>
                            {
                                if let (Some((s0, d0)), Some((s1, d1))) =
                                    (token_decs.get(&tk0), token_decs.get(&tk1))
                                {
                                    validated_pools.push(ValidatedPoolRecord {
                                        pool: pkey.clone(),
                                        protocol: "AerodromeCL".to_string(),
                                        pair_label: pair_label.clone(),
                                        token0: format!("{tk0:?}").to_lowercase(),
                                        token1: format!("{tk1:?}").to_lowercase(),
                                        token0_symbol: s0.clone(),
                                        token1_symbol: s1.clone(),
                                        token0_decimals: *d0,
                                        token1_decimals: *d1,
                                        factory: AERO_CL_FACTORY.to_lowercase(),
                                        router_or_quoter: AERO_CL_QUOTER.to_lowercase(),
                                        fee_or_tick_spacing: ts,
                                        effective_fee_bps_or_pips: fp,
                                        stable: false,
                                        liquidity_or_reserve0: l.to_string(),
                                        reserve1_if_v2: None,
                                        deployment_verified: true,
                                        previously_in_weth_usdc_baseline: is_baseline_pair,
                                    });
                                    verified_legs_by_pool.insert(
                                        pkey,
                                        VerifiedSwapLeg {
                                            pool,
                                            protocol: PoolProtocol::AerodromeCL,
                                            router_or_quoter: Address::from_str(AERO_CL_QUOTER)?,
                                            factory: Address::from_str(AERO_CL_FACTORY)?,
                                            fee_or_tick_spacing: ts,
                                            stable: false,
                                        },
                                    );
                                }
                            }
                            _ => excluded_pools.push(ExcludedPoolRecord {
                                protocol: "AerodromeCL".to_string(),
                                pair_label: pair_label.clone(),
                                pool: Some(pkey),
                                tier_desc: format!("tickSpacing={ts}"),
                                reason: if !fac_ok {
                                    "FACTORY_IDENTITY_MISMATCH"
                                } else {
                                    "ZERO_OR_UNAVAILABLE_LIQUIDITY_OR_FEE"
                                }
                                .to_string(),
                            }),
                        }
                    }
                }
                Err(_) => lookup_failures += 1,
            }
        }
    }
    let discovery_wall_ms = disc_t0.elapsed().as_millis() as u64;

    // 3. Generate validated directional routes (deduplicated, circular-free, borrowable-only).
    let (routes, rejected_routes) =
        generate_validated_routes(&validated_pools, &borrowable_symbols);

    let mut pools_by_protocol: BTreeMap<String, usize> = BTreeMap::new();
    let mut pools_by_pair: BTreeMap<String, usize> = BTreeMap::new();
    for p in &validated_pools {
        *pools_by_protocol.entry(p.protocol.clone()).or_default() += 1;
        *pools_by_pair.entry(p.pair_label.clone()).or_default() += 1;
    }
    let mut routes_by_pair: BTreeMap<String, usize> = BTreeMap::new();
    for r in &routes {
        *routes_by_pair.entry(r.pair_label.clone()).or_default() += 1;
    }

    // 4. Evaluate a bounded, cross-pair stratified sample of routes at snapshot_block using exact RPC quotes
    //    and the calibrated Phase 0.8.0.2.4.1 cost model (396,040 measured gas + signed-tx L1 fee).
    let eval_t0 = std::time::Instant::now();
    let mut routes_to_eval: Vec<&DirectionalRoute> = Vec::new();
    // Round-robin across pairs so non-WETH/USDC newly discovered pairs get priority coverage.
    let mut by_pair: BTreeMap<String, Vec<&DirectionalRoute>> = BTreeMap::new();
    for r in &routes {
        by_pair.entry(r.pair_label.clone()).or_default().push(r);
    }
    let mut idx = 0usize;
    while routes_to_eval.len() < max_routes_eval {
        let mut added = false;
        for group in by_pair.values() {
            if let Some(&r) = group.get(idx) {
                routes_to_eval.push(r);
                added = true;
                if routes_to_eval.len() >= max_routes_eval {
                    break;
                }
            }
        }
        if !added {
            break;
        }
        idx += 1;
    }

    let bal_fee_pct = match retry_rpc(max_retries, "bal_col", || async {
        Ok(vault.getProtocolFeesCollector().block(bid).call().await?._0)
    })
    .await
    {
        Ok(col) => {
            let c = IProtocolFeesCollectorBal::new(col, &provider);
            retry_rpc(max_retries, "bal_pct", || async {
                Ok(c.getFlashLoanFeePercentage().block(bid).call().await?._0)
            })
            .await
            .ok()
        }
        Err(_) => None,
    };
    let est_l1_eth_wei: u128 = retry_rpc(max_retries, "oracle_l1_fee", || async {
        let dummy = alloy::primitives::Bytes::from(vec![0xab_u8; 560]); // ~452B calldata + ~108B EIP-1559 envelope
        Ok(oracle.getL1Fee(dummy).block(bid).call().await?._0)
    })
    .await
    .ok()
    .and_then(|v| u128::try_from(v).ok())
    .unwrap_or(CALIBRATED_SIGNED_TX_L1_FALLBACK_WEI);

    let est_l2_eth_wei = base_fee_wei.saturating_mul(CALIBRATED_MEDIAN_GAS_UNITS as u128);

    let mut total_quote_attempts = 0usize;
    let mut quote_failures = 0usize;
    let mut pos_gross_candidates: Vec<CandidateEvaluation> = Vec::new();
    let mut pos_net_0_gwei = 0usize;

    for r in &routes_to_eval {
        let leg1 = &verified_legs_by_pool[&r.leg1_pool];
        let leg2 = &verified_legs_by_pool[&r.leg2_pool];
        let b_addr = token_addrs[&r.borrow_symbol];
        let i_addr = token_addrs[&r.inter_symbol];
        let (_, b_dec) = token_decs[&b_addr];
        for loan in default_loan_sizes(&r.borrow_symbol, b_dec) {
            total_quote_attempts += 1;
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            let q1 = match retry_rpc(3, "eval_leg1", || async {
                quote_leg_at_block(&provider, leg1, b_addr, i_addr, loan, bid).await
            })
            .await
            {
                Ok(v) => v,
                Err(_) => {
                    quote_failures += 1;
                    continue;
                }
            };
            if q1 == 0 {
                continue;
            }
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            let q2 = match retry_rpc(3, "eval_leg2", || async {
                quote_leg_at_block(&provider, leg2, i_addr, b_addr, q1, bid).await
            })
            .await
            {
                Ok(v) => v,
                Err(_) => {
                    quote_failures += 1;
                    continue;
                }
            };
            if q2 > loan {
                let gross = q2 - loan;
                let (net_pos_opt, pre_str, post_str) = if r.borrow_symbol == "WETH" {
                    let ff = bal_fee_pct
                        .map(|p| {
                            let scale = U256::from(1_000_000_000_000_000_000u128);
                            u128::try_from(
                                U256::from(loan)
                                    .saturating_mul(p)
                                    .saturating_add(scale - U256::from(1u8))
                                    / scale,
                            )
                            .unwrap_or(0)
                        })
                        .unwrap_or(0);
                    let pre = (gross as i128)
                        .saturating_sub(ff as i128)
                        .saturating_sub(est_l2_eth_wei as i128)
                        .saturating_sub(est_l1_eth_wei as i128);
                    let post = if pre > 0 {
                        compute_post_tax_net_wei(pre as u128)
                            .ok()
                            .map(|(_, n)| n as i128)
                            .unwrap_or(pre)
                    } else {
                        pre
                    };
                    if pre > 0 {
                        pos_net_0_gwei += 1;
                    }
                    (Some(pre > 0), Some(pre.to_string()), Some(post.to_string()))
                } else {
                    // Non-WETH borrow assets require an exact-block token/ETH rate; fail closed as None.
                    (None, None, None)
                };
                pos_gross_candidates.push(CandidateEvaluation {
                    block_number: snapshot_block,
                    block_hash: format!("{snapshot_hash:?}"),
                    borrow_symbol: r.borrow_symbol.clone(),
                    inter_symbol: r.inter_symbol.clone(),
                    pair_label: r.pair_label.clone(),
                    leg1_pool: r.leg1_pool.clone(),
                    leg1_protocol: r.leg1_protocol.clone(),
                    leg2_pool: r.leg2_pool.clone(),
                    leg2_protocol: r.leg2_protocol.clone(),
                    loan_amount_raw: loan.to_string(),
                    rpc_leg1_out_raw: q1.to_string(),
                    rpc_leg2_out_raw: q2.to_string(),
                    gross_spread_raw: gross.to_string(),
                    estimated_l2_fee_eth_wei: est_l2_eth_wei.to_string(),
                    estimated_l1_fee_eth_wei: est_l1_eth_wei.to_string(),
                    calibrated_gas_units: CALIBRATED_MEDIAN_GAS_UNITS,
                    net_positive_at_0_gwei: net_pos_opt,
                    pre_tax_net_0_gwei_raw: pre_str,
                    post_tax_net_0_gwei_raw: post_str,
                    independently_verified_rpc: true,
                });
            }
        }
    }
    let eval_wall_ms = eval_t0.elapsed().as_millis() as u64;

    let total_validated = validated_pools.len();
    let newly_validated = total_validated.saturating_sub(WETH_PREVIOUS_BASELINE_COUNT);
    let report = ExpandedUniverseReport {
        chain_id: BASE_CHAIN_ID,
        snapshot_block,
        snapshot_block_hash: format!("{snapshot_hash:?}"),
        rpc_url_redacted: redact_url(&rpc_url),
        previously_validated_pools: WETH_PREVIOUS_BASELINE_COUNT,
        newly_validated_pools: newly_validated,
        total_validated_pools: total_validated,
        previously_validated_routes: WETH_PREVIOUS_ROUTE_COUNT,
        total_validated_routes: routes.len(),
        invalid_or_duplicate_routes_rejected: rejected_routes,
        unsupported_protocols_excluded: vec![
            "Uniswap V4 (singleton PoolManager hooks not yet supported in FlashArbExecutor.sol)".to_string(),
            "Curve / StableSwap pools (custom invariants not yet supported)".to_string(),
            "Balancer V2 weighted/composable-stable swap pools (used as flash-loan lender only)".to_string(),
            "Maverick / PancakeSwap V3 / SushiSwap V3 (not yet in FlashArbExecutor approved routers)".to_string(),
        ],
        registry_stats: RegistryDiscoveryStats {
            attempted_factory_lookups: attempted_lookups,
            zero_address_no_pool: zero_no_pool,
            rpc_lookup_failures: lookup_failures,
            excluded_pools: excluded_pools.len(),
            validated_pools: total_validated,
            discovery_wall_ms,
        },
        tokens: token_records,
        validated_pools_by_protocol: pools_by_protocol,
        validated_pools_by_pair: pools_by_pair,
        validated_routes_by_pair: routes_by_pair,
        eval_blocks_sampled: vec![snapshot_block],
        eval_routes_checked: routes_to_eval.len(),
        eval_total_quote_attempts: total_quote_attempts,
        eval_quote_failures: quote_failures,
        eval_wall_ms,
        positive_gross_candidates_count: pos_gross_candidates.len(),
        positive_net_candidates_0_gwei_count: pos_net_0_gwei,
        independently_verified_candidate_count: pos_gross_candidates.len(),
        cost_model_assumptions: vec![
            "Gas: calibrated median 396,040 units from Phase 0.8.0.2.4.1 Anvil fork simulations of FlashArbExecutor.sol.".to_string(),
            "L1 data fee: Base GasPriceOracle.getL1Fee on a 560-byte signed-tx-sized payload at snapshot_block.".to_string(),
            "Flash-loan fee: Balancer V2 getFlashLoanFeePercentage() at snapshot_block.".to_string(),
            "Priority fee floor: 0 gwei (base fee only). Positive-net at 0 gwei does NOT guarantee inclusion.".to_string(),
            "Non-WETH borrow net profitability is left null/None when exact token/ETH conversion rate is not queried.".to_string(),
        ],
        limitations: vec![
            "Single-block exact RPC snapshot evaluation across a bounded stratified route sample (not a 30-day multi-block replay).".to_string(),
            "Only 4 DEX protocol families supported by FlashArbExecutor.sol are included; unsupported protocols are explicitly listed.".to_string(),
            "Finding positive-gross candidates in an expanded universe does NOT establish net profitability or winning arbitrage execution.".to_string(),
        ],
        validated_pools,
        excluded_pools,
        positive_gross_candidates: pos_gross_candidates,
    };

    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(&output_path, serde_json::to_string_pretty(&report)?)?;
    println!(
        "Phase 0.8.0.2.5 complete: pools={} (prev={}, new={}) routes={} (prev={}) | excluded={} lookup_fail={} | eval_routes={} attempts={} q_fail={} | pos_gross={} pos_net_0g={}",
        report.total_validated_pools,
        report.previously_validated_pools,
        report.newly_validated_pools,
        report.total_validated_routes,
        report.previously_validated_routes,
        report.registry_stats.excluded_pools,
        report.registry_stats.rpc_lookup_failures,
        report.eval_routes_checked,
        report.eval_total_quote_attempts,
        report.eval_quote_failures,
        report.positive_gross_candidates_count,
        report.positive_net_candidates_0_gwei_count,
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_pool(pool: &str, proto: &str, pair: &str, s0: &str, s1: &str) -> ValidatedPoolRecord {
        ValidatedPoolRecord {
            pool: pool.to_string(),
            protocol: proto.to_string(),
            pair_label: pair.to_string(),
            token0: "0x01".to_string(),
            token1: "0x02".to_string(),
            token0_symbol: s0.to_string(),
            token1_symbol: s1.to_string(),
            token0_decimals: 18,
            token1_decimals: 6,
            factory: "0x03".to_string(),
            router_or_quoter: "0x04".to_string(),
            fee_or_tick_spacing: 500,
            effective_fee_bps_or_pips: 500,
            stable: false,
            liquidity_or_reserve0: "100".to_string(),
            reserve1_if_v2: None,
            deployment_verified: true,
            previously_in_weth_usdc_baseline: false,
        }
    }

    #[test]
    fn test_route_generation_dedups_and_rejects_circular() {
        let p1 = mk_pool("0xaa", "UniswapV3", "USDC/WETH", "WETH", "USDC");
        let p2 = mk_pool("0xbb", "AerodromeV2", "USDC/WETH", "WETH", "USDC");
        let p_other_pair = mk_pool("0xcc", "UniswapV3", "WETH/cbBTC", "WETH", "cbBTC");
        let borrowable: BTreeSet<String> = ["WETH", "USDC"].iter().map(|s| s.to_string()).collect();

        let (routes, _rej) = generate_validated_routes(&[p1, p2, p_other_pair], &borrowable);
        // 2 ordered pairs of (p1,p2) x 2 borrowable directions = 4 routes; p_other_pair has no partner.
        assert_eq!(routes.len(), 4);
        assert!(routes.iter().all(|r| r.leg1_pool != r.leg2_pool));
        assert!(routes.iter().all(|r| r.borrow_symbol != r.inter_symbol));
    }

    #[test]
    fn test_zero_liquidity_excluded() {
        assert!(!is_valid_nonzero_liquidity(U256::ZERO));
        assert!(is_valid_nonzero_liquidity(U256::from(1u8)));
    }
}
